//! The attach failure policy (`ipc_policy`): how each kind of failed server
//! request is classified, what it does to the attachment, and that the loop
//! steps it covers survive a slow server and stop cleanly on a lost
//! connection.
use super::super::ipc_policy::{
    AttachFailureDisposition, AttachIpcFailure, AttachOp, absorb_attach_failure,
    classify_attach_error, classify_attach_ipc_error,
};
use super::super::state::{AttachLinkHealth, LinkLiveness};
use super::*;
use bmux_client::AttachOpenInfo;
use bmux_ipc::transport::ErasedIpcStream;
use bmux_ipc::{Envelope, EnvelopeKind, ErrorResponse, Response, ResponsePayload};
use bmux_pane_runtime_plugin_api::attach_runtime_commands as attach_terminal_commands;
use bmux_pane_runtime_plugin_api::pane_runtime_commands as pane_commands;
use bmux_test_support::wait::HANG_GUARD;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use switchy_thread::sync::atomic::{AtomicUsize, Ordering};

fn server_error(code: bmux_ipc::ErrorCode, message: &str) -> ClientError {
    ClientError::ServerError {
        code,
        message: message.to_string(),
    }
}

fn io_error(kind: std::io::ErrorKind) -> ClientError {
    ClientError::Transport(bmux_ipc::transport::IpcTransportError::Io(
        std::io::Error::new(kind, "synthetic"),
    ))
}

fn view() -> AttachViewState {
    AttachViewState::new(AttachOpenInfo {
        context_id: Some(Uuid::from_u128(10)),
        session_id: Uuid::from_u128(1),
        can_write: true,
    })
}

// ── Classification: one case per class ──────────────────────────────────

#[test]
fn gone_covers_closed_streams_missing_runtimes_and_not_attached() {
    for error in [
        server_error(bmux_ipc::ErrorCode::NotFound, "session runtime not found"),
        server_error(
            bmux_ipc::ErrorCode::Internal,
            "not attached to session runtime",
        ),
        server_error(
            bmux_ipc::ErrorCode::InvalidRequest,
            "attach-layout-state failed: NotAttached",
        ),
    ] {
        assert_eq!(
            classify_attach_ipc_error(&error),
            AttachIpcFailure::Gone,
            "{error}"
        );
    }
}

#[test]
fn transient_covers_timeouts_and_an_unavailable_server() {
    for error in [
        ClientError::Timeout(Duration::from_secs(5)),
        server_error(bmux_ipc::ErrorCode::Timeout, "host gave up"),
        server_error(bmux_ipc::ErrorCode::Unavailable, "host unavailable"),
    ] {
        assert_eq!(
            classify_attach_ipc_error(&error),
            AttachIpcFailure::Transient,
            "{error}"
        );
    }
}

#[test]
fn connection_lost_covers_every_transport_io_failure() {
    for kind in [
        std::io::ErrorKind::UnexpectedEof,
        std::io::ErrorKind::BrokenPipe,
        std::io::ErrorKind::ConnectionReset,
    ] {
        assert_eq!(
            classify_attach_ipc_error(&io_error(kind)),
            AttachIpcFailure::ConnectionLost,
            "{kind:?}"
        );
    }
}

#[test]
fn rejected_covers_other_server_refusals() {
    assert_eq!(
        classify_attach_ipc_error(&server_error(bmux_ipc::ErrorCode::Internal, "boom")),
        AttachIpcFailure::Rejected
    );
    assert_eq!(
        classify_attach_ipc_error(&server_error(
            bmux_ipc::ErrorCode::NotFound,
            "attach-retarget-context failed: ContextNotFound"
        )),
        AttachIpcFailure::Rejected
    );
}

#[test]
fn protocol_covers_disagreeing_peers() {
    assert_eq!(
        classify_attach_ipc_error(&ClientError::Protocol("bad response kind".into())),
        AttachIpcFailure::Protocol
    );
    assert_eq!(
        classify_attach_ipc_error(&ClientError::UnexpectedResponse("expected ack")),
        AttachIpcFailure::Protocol
    );
}

#[test]
fn local_covers_failures_on_this_side() {
    assert_eq!(
        classify_attach_ipc_error(&ClientError::Local("encode failed".into())),
        AttachIpcFailure::Local
    );
    // A terminal failure in a step is this side's, never the server's.
    let terminal = bmux_error::Error::from(std::io::Error::other("terminal write failed"));
    assert_eq!(classify_attach_error(&terminal), AttachIpcFailure::Local);
}

#[test]
fn step_failures_keep_their_class_through_wrapping() {
    // Readable attach messages, step labels and typed service errors all
    // still classify by the failure inside them.
    let readable =
        super::super::super::map_attach_client_error(ClientError::Timeout(Duration::from_secs(5)));
    assert_eq!(
        classify_attach_error(&readable),
        AttachIpcFailure::Transient
    );
    let readable_lost =
        super::super::super::map_attach_client_error(io_error(std::io::ErrorKind::UnexpectedEof));
    assert_eq!(
        classify_attach_error(&readable_lost),
        AttachIpcFailure::ConnectionLost
    );
    assert!(readable_lost.to_string().contains("connection lost"));
    let labelled: bmux_error::Result<()> =
        Err(server_error(bmux_ipc::ErrorCode::Unavailable, "busy"))
            .context(AttachOp::ContextSwitch);
    assert_eq!(
        classify_attach_error(&labelled.unwrap_err()),
        AttachIpcFailure::Transient
    );
    let typed = bmux_error::Error::from(bmux_plugin_sdk::TypedServiceClientError::from(
        bmux_plugin_sdk::TypedDispatchClientError::transport_failure(
            "clients-state",
            "current-client",
            bmux_plugin_sdk::TransportFailure::ConnectionLost(std::io::ErrorKind::BrokenPipe),
            "reader gone",
        ),
    ));
    assert_eq!(
        classify_attach_error(&typed),
        AttachIpcFailure::ConnectionLost
    );
    // A step failure with no typed error (an invalid action) is reported.
    assert_eq!(
        classify_attach_error(&bmux_error::err!("unknown action 'frobnicate'")),
        AttachIpcFailure::Rejected
    );
}

// ── The policy ──────────────────────────────────────────────────────────

#[test]
fn transient_failures_keep_running_resync_and_escalate_when_repeated() {
    let mut state = view();
    let timeout = || {
        bmux_error::Error::from(ClientError::Timeout(Duration::from_secs(5)))
            .context(AttachOp::ContextSwitch)
    };
    let disposition = absorb_attach_failure(&mut state, AttachOp::ServerEvent, timeout());
    assert!(matches!(disposition, AttachFailureDisposition::Continue));
    assert_eq!(
        state.transient_status.as_deref(),
        Some("server slow: context switch timed out; retrying sync")
    );
    assert!(state.link.resync_due().is_some());
    for _ in 1..AttachLinkHealth::UNRESPONSIVE_AFTER {
        let _ = absorb_attach_failure(&mut state, AttachOp::ServerEvent, timeout());
    }
    assert!(state.link.unresponsive());
    assert!(
        state
            .transient_status
            .as_deref()
            .unwrap()
            .starts_with("server unresponsive: context switch timed out (3 in a row)"),
        "{:?}",
        state.transient_status
    );
    state.link.note_round_trip();
    assert_eq!(state.link.consecutive_transient, 0);
}

#[test]
fn lost_input_is_reported_as_lost() {
    let mut state = view();
    let error =
        super::super::super::map_attach_client_error(ClientError::Timeout(Duration::from_secs(5)));
    let failed: bmux_error::Result<()> = Err(error).context(AttachOp::Input);
    let _ = absorb_attach_failure(&mut state, AttachOp::Action, failed.unwrap_err());
    assert_eq!(
        state.transient_status.as_deref(),
        Some("server slow: input timed out; input was not delivered")
    );
}

#[test]
fn rejections_are_shown_and_never_end_the_attachment() {
    let mut state = view();
    let disposition = absorb_attach_failure(
        &mut state,
        AttachOp::Action,
        bmux_error::Error::from(server_error(
            bmux_ipc::ErrorCode::InvalidRequest,
            "not allowed",
        )),
    );
    assert!(matches!(disposition, AttachFailureDisposition::Continue));
    assert_eq!(
        state.transient_status.as_deref(),
        Some("action failed: not allowed")
    );
    assert!(state.link.resync_due().is_none());
}

#[test]
fn gone_lost_and_local_failures_end_the_attachment_their_own_way() {
    let mut state = view();
    assert!(matches!(
        absorb_attach_failure(
            &mut state,
            AttachOp::OutputDrain,
            bmux_error::Error::from(server_error(
                bmux_ipc::ErrorCode::NotFound,
                "session runtime not found"
            )),
        ),
        AttachFailureDisposition::Exit(AttachExitReason::StreamClosed)
    ));
    assert!(matches!(
        absorb_attach_failure(
            &mut state,
            AttachOp::OutputDrain,
            bmux_error::Error::from(io_error(std::io::ErrorKind::BrokenPipe)),
        ),
        AttachFailureDisposition::Exit(AttachExitReason::ConnectionLost)
    ));
    assert!(matches!(
        absorb_attach_failure(
            &mut state,
            AttachOp::Action,
            bmux_error::Error::from(std::io::Error::other("terminal gone")),
        ),
        AttachFailureDisposition::Fatal(_)
    ));
}

#[test]
fn resync_attempts_back_off() {
    let mut link = AttachLinkHealth::default();
    link.request_resync();
    let first = link.resync_due().unwrap();
    link.request_resync();
    assert_eq!(
        link.resync_due(),
        Some(first),
        "a pending resync keeps its time"
    );
    let now = switchy_time::instant_now();
    link.resync_failed(now);
    let after_one = link.resync_due().unwrap() - now;
    link.resync_failed(now);
    let after_two = link.resync_due().unwrap() - now;
    assert!(after_two > after_one);
    for _ in 0..10 {
        link.resync_failed(now);
    }
    assert!(link.resync_due().unwrap() - now <= Duration::from_secs(5));
    link.resync_succeeded();
    assert_eq!(link.resync_due(), None);
}

#[test]
fn the_server_going_away_ends_attachments_that_cannot_reconnect() {
    assert!(AttachExitReason::StreamClosed.server_went_away());
    assert!(AttachExitReason::ConnectionLost.server_went_away());
    assert!(!AttachExitReason::Detached.server_went_away());
    assert!(!AttachExitReason::Quit.server_went_away());
    assert_eq!(
        attach_exit_message(AttachExitReason::ConnectionLost),
        Some("attach ended: connection to server lost")
    );
    assert_eq!(attach_exit_status_code(AttachExitReason::ConnectionLost), 1);
}

// ── The connection banner ───────────────────────────────────────────────

#[test]
fn the_degraded_banner_shows_while_the_server_is_unresponsive() {
    use super::super::connection_banner::ConnectionBanner;
    let mut state = view();
    let timeout = || bmux_error::Error::from(ClientError::Timeout(Duration::from_secs(5)));
    for _ in 1..AttachLinkHealth::UNRESPONSIVE_AFTER {
        let _ = absorb_attach_failure(&mut state, AttachOp::Resize, timeout());
        assert_eq!(state.link.banner(), None, "slow is not yet unresponsive");
    }
    let _ = absorb_attach_failure(&mut state, AttachOp::Resize, timeout());
    let banner = state.link.banner().expect("unresponsive");
    assert_eq!(banner, ConnectionBanner::Degraded);
    assert!(!banner.modal(), "a degraded link still takes input");
    // A request that completes clears it.
    state.link.note_round_trip();
    assert_eq!(state.link.banner(), None);
    // So does a resync that succeeds.
    for _ in 0..AttachLinkHealth::UNRESPONSIVE_AFTER {
        let _ = absorb_attach_failure(&mut state, AttachOp::Resize, timeout());
    }
    assert!(state.link.banner().is_some());
    state.link.resync_succeeded();
    assert_eq!(state.link.banner(), None);
}

// ── Link liveness: when timeouts mean the link is lost ─────────────────

fn timeout() -> bmux_error::Error {
    bmux_error::Error::from(ClientError::Timeout(Duration::from_secs(5)))
}

fn view_over(liveness: LinkLiveness) -> AttachViewState {
    let mut state = view();
    state.link = AttachLinkHealth::new(liveness);
    state
}

fn presumed_after() -> u32 {
    match LinkLiveness::REMOTE {
        LinkLiveness::Presumed {
            after_transient, ..
        } => after_transient,
        LinkLiveness::Patient => unreachable!("a remote link is presumed lost"),
    }
}

#[test]
fn the_connection_kind_chooses_the_liveness_policy() {
    assert_eq!(LinkLiveness::for_transport(true), LinkLiveness::Patient);
    assert_eq!(LinkLiveness::for_transport(false), LinkLiveness::REMOTE);
    assert_eq!(AttachLinkHealth::default().liveness, LinkLiveness::Patient);
}

#[test]
fn a_remote_link_whose_requests_keep_timing_out_is_presumed_lost() {
    let mut state = view_over(LinkLiveness::REMOTE);
    for _ in 1..presumed_after() {
        assert!(matches!(
            absorb_attach_failure(&mut state, AttachOp::Resize, timeout()),
            AttachFailureDisposition::Continue
        ));
    }
    assert!(matches!(
        absorb_attach_failure(&mut state, AttachOp::Resync, timeout()),
        AttachFailureDisposition::Exit(AttachExitReason::ConnectionLost)
    ));
}

#[test]
fn a_local_link_whose_requests_keep_timing_out_stays_slow() {
    let mut state = view_over(LinkLiveness::Patient);
    for _ in 0..presumed_after() * 4 {
        assert!(matches!(
            absorb_attach_failure(&mut state, AttachOp::Resize, timeout()),
            AttachFailureDisposition::Continue
        ));
    }
    assert!(state.link.unresponsive());
    assert_eq!(
        state.link.banner(),
        Some(super::super::connection_banner::ConnectionBanner::Degraded)
    );
}

#[test]
fn a_round_trip_between_timeouts_restarts_the_count() {
    let mut state = view_over(LinkLiveness::REMOTE);
    for answered in [
        AttachLinkHealth::note_round_trip as fn(&mut AttachLinkHealth),
        AttachLinkHealth::resync_succeeded,
    ] {
        for _ in 1..presumed_after() {
            assert!(matches!(
                absorb_attach_failure(&mut state, AttachOp::Resize, timeout()),
                AttachFailureDisposition::Continue
            ));
        }
        answered(&mut state.link);
        assert_eq!(state.link.transient_since, None);
    }
    assert!(matches!(
        absorb_attach_failure(&mut state, AttachOp::Resize, timeout()),
        AttachFailureDisposition::Continue
    ));
}

#[switchy_async::test(start_paused = true)]
async fn a_remote_link_failing_for_the_stall_window_is_presumed_lost() {
    let LinkLiveness::Presumed { stall_window, .. } = LinkLiveness::REMOTE else {
        unreachable!("a remote link is presumed lost");
    };
    let mut state = view_over(LinkLiveness::REMOTE);
    assert!(matches!(
        absorb_attach_failure(&mut state, AttachOp::Resize, timeout()),
        AttachFailureDisposition::Continue
    ));
    // Short of the window, a second failure is still a slow server.
    switchy_async::time::advance(stall_window.saturating_sub(Duration::from_millis(1))).await;
    assert!(matches!(
        absorb_attach_failure(&mut state, AttachOp::Resize, timeout()),
        AttachFailureDisposition::Continue
    ));
    // A round trip ends the run of failures, and with it the window.
    state.link.note_round_trip();
    assert!(matches!(
        absorb_attach_failure(&mut state, AttachOp::Resize, timeout()),
        AttachFailureDisposition::Continue
    ));
    switchy_async::time::advance(stall_window).await;
    assert!(matches!(
        absorb_attach_failure(&mut state, AttachOp::Resize, timeout()),
        AttachFailureDisposition::Exit(AttachExitReason::ConnectionLost)
    ));

    // A local link never is, however long its requests fail.
    let mut local = view_over(LinkLiveness::Patient);
    let _ = absorb_attach_failure(&mut local, AttachOp::Resize, timeout());
    switchy_async::time::advance(stall_window * 10).await;
    assert!(matches!(
        absorb_attach_failure(&mut local, AttachOp::Resize, timeout()),
        AttachFailureDisposition::Continue
    ));
}

fn rejected_resync(state: &mut AttachViewState) {
    let error =
        bmux_error::Error::from(server_error(bmux_ipc::ErrorCode::InvalidRequest, "denied"));
    assert!(matches!(
        absorb_attach_failure(state, AttachOp::Resync, error),
        AttachFailureDisposition::Continue
    ));
    state.link.resync_failed(switchy_time::instant_now());
}

#[test]
fn repeated_rejected_resyncs_stall_until_the_user_retries() {
    use super::super::connection_banner::{BannerAction, ConnectionBanner};
    let mut state = view();
    state.link.request_resync();
    for _ in 1..AttachLinkHealth::STALL_AFTER_REJECTED_RESYNCS {
        rejected_resync(&mut state);
        assert!(state.link.resync_due().is_some(), "retried on its own");
        assert_eq!(state.link.banner(), None);
    }
    rejected_resync(&mut state);
    // Capped: no more automatic attempts; the banner says why and takes keys.
    assert_eq!(state.link.resync_due(), None);
    let banner = state.link.banner().expect("stalled");
    assert_eq!(
        banner,
        ConnectionBanner::Stalled {
            reason: "resync failed: denied".to_owned()
        }
    );
    assert!(banner.modal());
    assert_eq!(banner.action_for('r'), Some(BannerAction::Retry));
    assert!(banner.text().contains("press r to retry"));

    // r: one attempt now; refused again, it stalls again at once.
    state.link.retry_stalled();
    assert_eq!(state.link.banner(), None);
    assert!(state.link.resync_due().is_some());
    rejected_resync(&mut state);
    assert!(state.link.banner().is_some());
    assert_eq!(state.link.resync_due(), None);

    // A resync that succeeds ends the stall.
    state.link.retry_stalled();
    state.link.resync_succeeded();
    assert_eq!(state.link.banner(), None);
    assert_eq!(state.link.consecutive_rejected_resyncs, 0);
}

#[test]
fn only_rejections_in_a_row_stall_resyncs() {
    let mut state = view();
    state.link.request_resync();
    for _ in 1..AttachLinkHealth::STALL_AFTER_REJECTED_RESYNCS {
        rejected_resync(&mut state);
    }
    // A slow server in between: the refusals are no longer in a row.
    let _ = absorb_attach_failure(
        &mut state,
        AttachOp::Resync,
        bmux_error::Error::from(ClientError::Timeout(Duration::from_secs(5))),
    );
    state.link.resync_failed(switchy_time::instant_now());
    rejected_resync(&mut state);
    assert!(state.link.stalled.is_none());
    assert!(state.link.resync_due().is_some());
}

/// The attach loop must never `?` a server request: every IPC-carrying step
/// goes through `attach_try!` (the attach failure policy).
#[test]
fn attach_loop_routes_server_requests_through_the_failure_policy() {
    let source = include_str!("runtime.rs");
    let start = source
        .find("'attach_loop: loop {")
        .expect("attach loop start");
    let end = source[start..]
        .find("// ── After 'attach_loop ──")
        .map(|offset| start + offset)
        .expect("attach loop end marker");
    let forbidden = [
        ".await?",
        "map_attach_client_error)?",
        "Err(map_attach_client_error",
    ];
    let offenders: Vec<_> = source[start..end]
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim_start().starts_with("//"))
        .filter(|(_, line)| forbidden.iter().any(|pattern| line.contains(pattern)))
        .map(|(index, line)| format!("loop line {}: {}", index + 1, line.trim()))
        .collect();
    assert!(
        offenders.is_empty(),
        "server requests in the attach loop must go through attach_try!:\n{}",
        offenders.join("\n")
    );
}

// ── Steps against a scripted server ─────────────────────────────────────

/// What the scripted server does with one request.
pub(super) enum Reply {
    /// Answer a typed service call with this encoded result.
    Service(Vec<u8>),
    /// Answer with a server error.
    Error(bmux_ipc::ErrorCode, &'static str),
    /// Answer that the attach stream is gone, then say why.
    Gone(bmux_ipc::Event),
    /// Never answer (the client times out).
    Silence,
    /// Close the connection.
    Hangup,
}

fn service<T: serde::Serialize>(value: &T) -> Reply {
    Reply::Service(bmux_plugin_sdk::encode_service_message(value).unwrap())
}

/// A client whose server answers the handshake, then each request with the
/// next scripted reply; it records the operation of every service request.
pub(super) async fn scripted_client(
    replies: Vec<Reply>,
    timeout: Duration,
) -> (StreamingBmuxClient, Arc<Mutex<Vec<String>>>) {
    let (client_stream, server_stream) = switchy_async::io::duplex(1 << 16);
    let operations = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&operations);
    switchy_async::task::spawn(async move {
        let mut replies = VecDeque::from(replies);
        let mut stream = ErasedIpcStream::new(Box::new(server_stream));
        let mut handshake = true;
        while let Ok(envelope) = stream.recv_envelope().await {
            let request: bmux_ipc::Request = bmux_ipc::decode(&envelope.payload).unwrap();
            let mut why = None;
            let response = if handshake {
                handshake = false;
                let bmux_ipc::Request::Hello { contract, .. } = request else {
                    panic!("expected hello");
                };
                Response::Ok(ResponsePayload::HelloNegotiated {
                    negotiated: bmux_ipc::NegotiatedProtocol {
                        wire_epoch: contract.wire_epoch,
                        revision: contract.revisions.max,
                        capabilities: Vec::new(),
                    },
                })
            } else {
                if let bmux_ipc::Request::InvokeService { operation, .. } = &request {
                    seen.lock().unwrap().push(operation.clone());
                }
                match replies.pop_front().unwrap_or(Reply::Hangup) {
                    Reply::Gone(event) => {
                        why = Some(event);
                        Response::Err(ErrorResponse {
                            code: bmux_ipc::ErrorCode::NotFound,
                            message: "session runtime not found".to_owned(),
                        })
                    }
                    Reply::Service(payload) => {
                        Response::Ok(ResponsePayload::ServiceInvoked { payload })
                    }
                    Reply::Error(code, message) => Response::Err(ErrorResponse {
                        code,
                        message: message.to_string(),
                    }),
                    Reply::Silence => continue,
                    Reply::Hangup => return,
                }
            };
            if stream
                .send_envelope(&Envelope::new(
                    envelope.request_id,
                    EnvelopeKind::Response,
                    bmux_ipc::encode(&response).unwrap(),
                ))
                .await
                .is_err()
            {
                return;
            }
            if let Some(event) = why {
                let event = bmux_ipc::encode(&event).unwrap();
                stream
                    .send_envelope(&Envelope::new(0, EnvelopeKind::Event, event))
                    .await
                    .unwrap();
            }
        }
    });
    let client = bmux_client::BmuxClient::connect_with_bridge_stream(
        ErasedIpcStream::new(Box::new(client_stream)),
        timeout,
        "attach-failure-test",
        Uuid::new_v4(),
        bmux_ipc::compression_policy::ConnectionLocality::Local,
    )
    .await
    .unwrap();
    (
        StreamingBmuxClient::from_client(client).unwrap(),
        operations,
    )
}

fn retarget_ready(session_id: Uuid, context_id: Uuid) -> Reply {
    service(&Ok::<_, attach_terminal_commands::AttachCommandError>(
        attach_terminal_commands::AttachRetargetReady {
            session_id,
            context_id: Some(context_id),
            can_write: false,
            cols: 80,
            rows: 24,
            top_inset: 0,
            right_inset: 0,
            bottom_inset: 0,
            left_inset: 0,
        },
    ))
}

#[switchy_async::test]
async fn retarget_keeps_the_confirmed_target_and_drops_the_stale_view_when_hydrate_fails() {
    let mut state = super::tests::attach_view_state_with_scrollback_fixture();
    state.attached_context_id = Some(Uuid::from_u128(10));
    assert!(state.cached_layout_state.is_some());
    let new_session = Uuid::from_u128(2);
    let new_context = Uuid::from_u128(20);
    let (mut client, operations) = scripted_client(
        vec![
            retarget_ready(new_session, new_context),
            Reply::Error(bmux_ipc::ErrorCode::Timeout, "host gave up"),
        ],
        HANG_GUARD,
    )
    .await;

    let error = retarget_attach_to_context(&mut client, &mut state, new_context)
        .await
        .expect_err("hydrate failed");

    assert_eq!(
        classify_attach_ipc_error(&error),
        AttachIpcFailure::Transient
    );
    // The server moved this client: the target is the one it confirmed,
    // never rolled back to a session it no longer has this client in...
    assert_eq!(state.attached_id, new_session);
    assert_eq!(state.attached_context_id, Some(new_context));
    assert!(!state.can_write);
    // ...and nothing of the old target is shown or sent input under it.
    assert!(state.cached_layout_state.is_none());
    assert!(state.pane_buffers.is_empty());
    // The confirmed target is rehydrated at the next opportunity; the
    // retarget request is never replayed.
    assert!(state.link.resync_due().is_some());
    assert!(!state.link.retarget_unconfirmed);
    assert_eq!(
        operations.lock().unwrap().as_slice(),
        ["attach-retarget-context", "attach-snapshot-state"]
    );
}

#[switchy_async::test]
async fn retarget_that_times_out_leaves_the_target_and_asks_the_server_at_resync() {
    let mut state = view();
    let old_session = state.attached_id;
    state.driver_geometry = Some(TerminalGeometry { cols: 80, rows: 24 });
    let server_session = Uuid::from_u128(3);
    let server_context = Uuid::from_u128(30);
    let (mut client, operations) = scripted_client(
        vec![
            Reply::Error(bmux_ipc::ErrorCode::Timeout, "request timed out after 5s"),
            // The resync asks the server what is attached...
            service(&Ok::<_, clients_state::ClientQueryError>(ClientSummary {
                id: Uuid::new_v4(),
                selected_session_id: Some(server_session),
                selected_context_id: Some(server_context),
                following_client_id: None,
                following_global: false,
            })),
            // ...publishes its viewport there, then rehydrates (still slow).
            service(&Ok::<_, attach_terminal_commands::AttachCommandError>(
                attach_terminal_commands::AttachViewportSet {
                    session_id: server_session,
                    cols: 80,
                    rows: 24,
                    top_inset: 0,
                    right_inset: 0,
                    bottom_inset: 0,
                    left_inset: 0,
                    context_id: Some(server_context),
                },
            )),
            Reply::Error(bmux_ipc::ErrorCode::Unavailable, "host unavailable"),
        ],
        HANG_GUARD,
    )
    .await;

    let error = retarget_attach_to_context(&mut client, &mut state, server_context)
        .await
        .expect_err("retarget timed out");
    assert_eq!(
        classify_attach_ipc_error(&error),
        AttachIpcFailure::Transient
    );
    assert_eq!(state.attached_id, old_session, "nothing changed locally");
    assert!(state.link.retarget_unconfirmed);
    assert!(state.link.resync_due().is_some());

    let resync = resync_attach_view(&mut client, &mut state)
        .await
        .expect_err("hydrate still slow");
    assert_eq!(classify_attach_error(&resync), AttachIpcFailure::Transient);
    assert_eq!(state.attached_id, server_session);
    assert_eq!(state.attached_context_id, Some(server_context));
    assert_eq!(
        operations.lock().unwrap().as_slice(),
        [
            "attach-retarget-context",
            "current-client",
            "attach-set-viewport",
            "attach-snapshot-state"
        ],
        "the retarget is never replayed"
    );
}

/// The context-change server event: a slow retarget keeps the attachment
/// running (the motivating crash).
#[switchy_async::test]
async fn context_switch_event_survives_a_slow_server() {
    let mut state = view();
    let self_client_id = Uuid::new_v4();
    let config = BmuxConfig::default();
    let mut processor = InputProcessor::new(attach_keymap_from_config(&config), false);
    let mut display_capture = DisplayCaptureFanout::default();
    let mut perf = perf_telemetry::PerfEventEmitter::new(
        perf_telemetry::PerfCaptureSettings::from_config(&config),
    );
    let mut pane_output_pending = false;
    let (mut client, _) = scripted_client(
        vec![Reply::Error(
            bmux_ipc::ErrorCode::Timeout,
            "request timed out after 5s",
        )],
        HANG_GUARD,
    )
    .await;
    let event = bmux_client::ServerEvent::PluginBusEvent {
        kind: bmux_contexts_plugin_api::contexts_events::EVENT_KIND
            .as_str()
            .to_string(),
        payload: serde_json::to_vec(
            &bmux_contexts_plugin_api::contexts_events::ContextEvent::SessionActiveContextChanged {
                session_id: state.attached_id,
                context_id: Uuid::from_u128(11),
                initiator_client_id: Some(self_client_id),
            },
        )
        .unwrap(),
    };
    let error = handle_attach_stream_server_event(
        event,
        &mut client,
        &mut processor,
        None,
        self_client_id,
        false,
        &mut state,
        &mut display_capture,
        None,
        &config,
        &mut perf,
        &mut pane_output_pending,
    )
    .await
    .err()
    .expect("retarget timed out");

    assert!(matches!(
        absorb_attach_failure(&mut state, AttachOp::ServerEvent, error),
        AttachFailureDisposition::Continue
    ));
    assert_eq!(
        state.transient_status.as_deref(),
        Some("server slow: context switch timed out; retrying sync")
    );
    assert_eq!(state.attached_id, Uuid::from_u128(1));
}

/// Another client detached this one, or its session was removed: a request may
/// fail for it before the event that says so arrives, which decides how the
/// attachment ends, at once.
#[switchy_async::test]
async fn a_gone_stream_ends_as_the_event_after_it_says() {
    use bmux_clients_plugin_api::clients_events::{self, ClientEvent};
    use bmux_sessions_plugin_api::sessions_events::{self, SessionEvent};

    fn bus(kind: &str, event: &impl serde::Serialize) -> bmux_ipc::Event {
        bmux_ipc::Event::PluginBusEvent {
            kind: kind.to_owned(),
            payload: serde_json::to_vec(event).unwrap(),
        }
    }
    let detached = |client_id| {
        let event = ClientEvent::Detached { client_id };
        bus(clients_events::EVENT_KIND.as_str(), &event)
    };
    let removed = |session_id| {
        let event = SessionEvent::Removed { session_id };
        bus(sessions_events::EVENT_KIND.as_str(), &event)
    };
    let (me, other) = (Uuid::from_u128(7), Uuid::from_u128(8));
    for (event, expected, says_why) in [
        (detached(me), AttachExitReason::Detached, true),
        (
            removed(view().attached_id),
            AttachExitReason::StreamClosed,
            true,
        ),
        // Nothing says why: they are about others.
        (detached(other), AttachExitReason::StreamClosed, false),
        (removed(other), AttachExitReason::StreamClosed, false),
    ] {
        let mut state = view();
        let (mut client, _) = scripted_client(vec![Reply::Gone(event)], HANG_GUARD).await;
        let geometry = TerminalGeometry {
            cols: 100,
            rows: 30,
        };
        let error = update_attach_viewport_with_geometry(&mut client, &state, geometry)
            .await
            .expect_err("the stream is gone");
        assert!(matches!(
            absorb_attach_failure(&mut state, AttachOp::Resize, error.into()),
            AttachFailureDisposition::Exit(AttachExitReason::StreamClosed)
        ));
        assert!(state.stream_gone);
        let asked = switchy_time::instant_now();
        let reason = gone_stream_exit_reason(&mut client, me, state.attached_id).await;
        assert_eq!(reason, expected);
        assert_eq!(asked.elapsed() < GONE_STREAM_EVENT_WAIT, says_why);
    }
}

#[switchy_async::test]
async fn resize_survives_a_request_timeout() {
    let mut state = view();
    let (mut client, _) = scripted_client(vec![Reply::Silence], Duration::from_millis(50)).await;
    let error = update_attach_viewport_with_geometry(
        &mut client,
        &state,
        TerminalGeometry {
            cols: 100,
            rows: 30,
        },
    )
    .await
    .expect_err("server never answers");
    assert!(matches!(error, ClientError::Timeout(_)), "{error:?}");
    assert!(matches!(
        absorb_attach_failure(&mut state, AttachOp::Resize, error.into()),
        AttachFailureDisposition::Continue
    ));
    assert_eq!(
        state.transient_status.as_deref(),
        Some("server slow: resize timed out; retrying sync")
    );
}

#[switchy_async::test]
async fn output_drain_survives_an_unavailable_server_and_stops_on_a_lost_connection() {
    let mut state = view();
    let pane = Uuid::new_v4();
    let (mut client, _) = scripted_client(
        vec![
            Reply::Error(bmux_ipc::ErrorCode::Unavailable, "host unavailable"),
            Reply::Hangup,
        ],
        HANG_GUARD,
    )
    .await;
    let slow = attach_pane_frames_streaming(&mut client, state.attached_id, vec![pane], 0)
        .await
        .expect_err("unavailable");
    assert!(matches!(
        absorb_attach_failure(&mut state, AttachOp::OutputDrain, slow.into()),
        AttachFailureDisposition::Continue
    ));

    let lost = attach_pane_frames_streaming(&mut client, state.attached_id, vec![pane], 0)
        .await
        .expect_err("hung up");
    assert!(matches!(
        absorb_attach_failure(&mut state, AttachOp::OutputDrain, lost.into()),
        AttachFailureDisposition::Exit(AttachExitReason::ConnectionLost)
    ));
}

// ── Native provider path ────────────────────────────────────────────────

/// A terminal that counts restorations.
struct CountingTerminal {
    inner: HeadlessAttachTerminal,
    restored: Arc<AtomicUsize>,
}

impl Write for CountingTerminal {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl AttachTerminal for CountingTerminal {
    fn geometry(&self) -> TerminalGeometry {
        self.inner.geometry()
    }

    fn enter_attach_mode(
        &mut self,
        kitty_keyboard_enabled: bool,
        mouse_capture_enabled: bool,
        outer_paste_capture_enabled: bool,
    ) -> Result<bool> {
        self.inner.enter_attach_mode(
            kitty_keyboard_enabled,
            mouse_capture_enabled,
            outer_paste_capture_enabled,
        )
    }

    fn next_event(&mut self) -> AttachTerminalEventFuture<'_> {
        self.inner.next_event()
    }

    fn restore_after_attach_ui(&mut self) -> Result<()> {
        self.restored.fetch_add(1, Ordering::SeqCst);
        self.inner.restore_after_attach_ui()
    }

    #[cfg(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    ))]
    fn detect_image_capabilities(&mut self) -> bmux_image::host_caps::HostImageCapabilities {
        self.inner.detect_image_capabilities()
    }

    fn detect_left_right_margins(&mut self) -> Option<bool> {
        self.inner.detect_left_right_margins()
    }
}

/// A provider session that fails its event stream and every request.
#[derive(Debug)]
struct FailingSession {
    event_error: bmux_client::AttachSessionError,
}

/// A provider snapshot of an empty scene.
fn empty_provider_snapshot() -> bmux_client::AttachProviderSnapshot {
    bmux_client::AttachProviderSnapshot {
        view_revision: bmux_client::AttachViewRevision(1),
        event_sequence: bmux_client::AttachDeltaSequence(1),
        scene: bmux_attach_layout_protocol::AttachScene {
            session_id: Uuid::nil(),
            focus: bmux_attach_layout_protocol::AttachFocusTarget::None,
            surfaces: Vec::new(),
        },
        streams: Vec::new(),
        resume: bmux_client::AttachResumeState {
            view_revision: bmux_client::AttachViewRevision(1),
            event_sequence: bmux_client::AttachDeltaSequence(1),
            streams: Vec::new(),
            provider_token: Vec::new(),
        },
    }
}

impl AttachSession for FailingSession {
    fn initial_snapshot(
        &mut self,
    ) -> bmux_client::AttachSessionFuture<'_, bmux_client::AttachProviderSnapshot> {
        Box::pin(async { Ok(empty_provider_snapshot()) })
    }

    fn next_event(&mut self) -> bmux_client::AttachSessionFuture<'_, AttachProviderEvent> {
        let error = self.event_error.clone();
        Box::pin(async move {
            switchy_async::time::sleep(Duration::from_millis(20)).await;
            Err(error)
        })
    }

    fn send_input(
        &mut self,
        _input: AttachProviderInput,
    ) -> bmux_client::AttachSessionFuture<'_, bmux_client::AttachProviderAck> {
        Box::pin(async {
            Err(bmux_client::AttachSessionError::Provider {
                reason: "slow".into(),
            })
        })
    }

    fn update_viewport(
        &mut self,
        _viewport: AttachProviderViewport,
    ) -> bmux_client::AttachSessionFuture<'_, bmux_client::AttachProviderAck> {
        Box::pin(async {
            Ok(bmux_client::AttachProviderAck {
                command_id: None,
                accepted: true,
                message: None,
            })
        })
    }

    fn execute_action(
        &mut self,
        _action: bmux_client::AttachProviderAction,
    ) -> bmux_client::AttachSessionFuture<'_, bmux_client::AttachProviderAck> {
        Box::pin(async {
            Err(bmux_client::AttachSessionError::Provider {
                reason: "slow".into(),
            })
        })
    }

    fn detach(&mut self) -> bmux_client::AttachSessionFuture<'_, bmux_client::AttachDetachOutcome> {
        Box::pin(async { Err(bmux_client::AttachSessionError::Detached) })
    }
}

#[switchy_async::test]
async fn native_provider_stops_cleanly_with_connection_lost_and_restores_the_terminal() {
    let (inner, handle) = HeadlessAttachTerminal::new(80, 24);
    let restored = Arc::new(AtomicUsize::new(0));
    let mut terminal = CountingTerminal {
        inner,
        restored: Arc::clone(&restored),
    };
    // A failed request (here a resize) loses only that request.
    handle.resize(100, 30).unwrap();
    let outcome = run_native_attach_session_with_terminal(
        Box::new(FailingSession {
            event_error: bmux_client::AttachSessionError::Provider {
                reason: "transport closed".into(),
            },
        }),
        &mut terminal,
        None,
    )
    .await
    .expect("a lost provider connection is a clean stop");
    assert_eq!(outcome.exit_reason, AttachExitReason::ConnectionLost);
    assert_eq!(outcome.status_code, 1);
    assert!(restored.load(Ordering::SeqCst) >= 1);
}

#[switchy_async::test]
async fn native_provider_error_exits_still_restore_the_terminal() {
    let (inner, _handle) = HeadlessAttachTerminal::new(80, 24);
    let restored = Arc::new(AtomicUsize::new(0));
    let mut terminal = CountingTerminal {
        inner,
        restored: Arc::clone(&restored),
    };
    let error = run_native_attach_session_with_terminal(
        Box::new(FailingSession {
            event_error: bmux_client::AttachSessionError::SequenceGap {
                expected: 2,
                actual: 9,
            },
        }),
        &mut terminal,
        None,
    )
    .await
    .expect_err("a continuity violation cannot be recovered on the native path");
    assert!(error.to_string().contains("sequence gap"), "{error:#}");
    assert!(restored.load(Ordering::SeqCst) >= 1);
}

// ── Reconnecting in place, end to end ───────────────────────────────────

/// A fake server for a whole attachment: it admits the client to one session
/// and serves its layout and snapshot (one empty pane); anything else is
/// answered "not found". It records the operations it served and hangs up
/// when `kill` is notified; while `silent`, it reads requests and never
/// answers them (a network path that died without a reset).
struct FakeAttachServer {
    operations: Arc<Mutex<Vec<String>>>,
    /// What each operation in `operations` was asked with.
    payloads: Arc<Mutex<Vec<Vec<u8>>>>,
    kill: Arc<switchy_async::sync::Notify>,
    silent: Arc<switchy_thread::sync::atomic::AtomicBool>,
    /// Requests read while `silent`.
    unanswered: Arc<AtomicUsize>,
    answers: Arc<Mutex<BTreeMap<&'static str, FakeAnswer>>>,
    /// Sends to the client, while the connection is open.
    events: std::sync::Weak<SharedWriter>,
}

/// What the fake server does with an operation instead of its usual reply.
#[derive(Clone)]
enum FakeAnswer {
    Reply(Vec<u8>),
    Refuse,
    /// The server cannot do it now.
    Unavailable,
    Silence,
}

impl FakeAnswer {
    /// What the server sends, if anything.
    fn response(self) -> Option<Response> {
        match self {
            Self::Reply(payload) => Some(Response::Ok(ResponsePayload::ServiceInvoked { payload })),
            Self::Refuse => Some(Response::Err(ErrorResponse {
                code: bmux_ipc::ErrorCode::InvalidRequest,
                message: "refused by the fake server".to_string(),
            })),
            Self::Unavailable => Some(Response::Err(ErrorResponse {
                code: bmux_ipc::ErrorCode::Unavailable,
                message: "the fake server is busy".to_string(),
            })),
            Self::Silence => None,
        }
    }
}

type SharedWriter = switchy_async::sync::Mutex<bmux_ipc::transport::ErasedIpcStreamWriter>;

/// Whether the fake server still has the session.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FakeSession {
    Present,
    Gone,
}

const FAKE_SESSION: Uuid = Uuid::from_u128(0x5e55);
const FAKE_CONTEXT: Uuid = Uuid::from_u128(0xc0de);
const FAKE_PANE: Uuid = Uuid::from_u128(0x9a4e);

fn fake_layout_payload(zoomed: Option<bool>) -> Vec<u8> {
    fake_layout_payload_of(&[FAKE_PANE], zoomed)
}

/// The layout of `panes`, one above the other; the first has the focus.
fn fake_layout_payload_of(panes: &[Uuid], zoomed: Option<bool>) -> Vec<u8> {
    use bmux_attach_layout_protocol::{
        AttachFocusTarget, AttachRect, AttachScene, AttachSurface, AttachSurfaceKind,
        PaneLayoutNode, PaneSplitDirection, PaneState, PaneSummary,
    };
    let height = 24 / u16::try_from(panes.len()).unwrap();
    let mut summaries = Vec::new();
    let mut surfaces = Vec::new();
    let mut root = None;
    for (index, &pane_id) in (0_u16..).zip(panes) {
        let first = index == 0;
        summaries.push(PaneSummary {
            id: pane_id,
            index: u32::from(index) + 1,
            name: None,
            focused: first,
            state: PaneState::Running,
            state_reason: None,
        });
        surfaces.push(AttachSurface {
            id: Uuid::from_u128(0x5f + u128::from(index)),
            kind: AttachSurfaceKind::Pane,
            layer: bmux_attach_layout_protocol::AttachLayer::Pane,
            z: 0,
            pane_id: Some(pane_id),
            rect: AttachRect {
                x: 0,
                y: index * height,
                w: 80,
                h: height,
            },
            content_rect: AttachRect {
                x: 1,
                y: index * height + 1,
                w: 78,
                h: height - 2,
            },
            interactive_regions: Vec::new(),
            opaque: true,
            visible: true,
            accepts_input: true,
            cursor_owner: first,
        });
        let leaf = PaneLayoutNode::Leaf { pane_id };
        root = Some(match root {
            None => leaf,
            Some(above) => PaneLayoutNode::Split {
                direction: PaneSplitDirection::Horizontal,
                ratio_percent: 50,
                first: Box::new(above),
                second: Box::new(leaf),
            },
        });
    }
    let mut payload = serde_json::json!({
        "panes": summaries,
        "layout_root": root.unwrap(),
        "scene": AttachScene {
            session_id: FAKE_SESSION,
            focus: AttachFocusTarget::Pane { pane_id: panes[0] },
            surfaces,
        },
    });
    if let Some(zoomed) = zoomed {
        payload["zoomed"] = serde_json::Value::Bool(zoomed);
    }
    serde_json::to_vec(&payload).unwrap()
}

fn agreed(contract: &bmux_ipc::ProtocolContract) -> Response {
    Response::Ok(ResponsePayload::HelloNegotiated {
        negotiated: bmux_ipc::NegotiatedProtocol {
            wire_epoch: contract.wire_epoch,
            revision: contract.revisions.max,
            capabilities: Vec::new(),
        },
    })
}

fn fake_reply(operation: &str, session: FakeSession) -> Response {
    use bmux_pane_runtime_plugin_api::attach_runtime_state as state;
    let ok = |payload: Vec<u8>| Response::Ok(ResponsePayload::ServiceInvoked { payload });
    match operation {
        "current-client" => ok(bmux_plugin_sdk::encode_service_message(&Ok::<
            _,
            clients_state::ClientQueryError,
        >(
            ClientSummary {
                id: Uuid::from_u128(0xc11e),
                selected_session_id: Some(FAKE_SESSION),
                selected_context_id: Some(FAKE_CONTEXT),
                following_client_id: None,
                following_global: false,
            },
        ))
        .unwrap()),
        "attach-session" | "attach-context" => {
            ok(bmux_plugin_sdk::encode_service_message(&match session {
                FakeSession::Present => Ok(attach_terminal_commands::AttachGrant {
                    token: Uuid::new_v4(),
                    session_id: FAKE_SESSION,
                    context_id: Some(FAKE_CONTEXT),
                    expires_epoch_ms: u64::MAX,
                }),
                FakeSession::Gone => {
                    Err(attach_terminal_commands::AttachCommandError::ContextNotFound)
                }
            })
            .unwrap())
        }
        "attach-open" => ok(bmux_plugin_sdk::encode_service_message(&Ok::<
            _,
            attach_terminal_commands::AttachCommandError,
        >(
            attach_terminal_commands::AttachReady {
                session_id: FAKE_SESSION,
                context_id: Some(FAKE_CONTEXT),
                can_write: true,
            },
        ))
        .unwrap()),
        "attach-set-viewport" => ok(bmux_plugin_sdk::encode_service_message(&Ok::<
            _,
            attach_terminal_commands::AttachCommandError,
        >(
            attach_terminal_commands::AttachViewportSet {
                session_id: FAKE_SESSION,
                cols: 80,
                rows: 24,
                top_inset: 0,
                right_inset: 0,
                bottom_inset: 0,
                left_inset: 0,
                context_id: Some(FAKE_CONTEXT),
            },
        ))
        .unwrap()),
        "attach-snapshot-state" => ok(bmux_plugin_sdk::encode_service_message(&Ok::<
            _,
            state::AttachStateError,
        >(
            state::AttachSnapshot {
                session_id: FAKE_SESSION,
                context_id: Some(FAKE_CONTEXT),
                focused_pane_id: FAKE_PANE,
                zoomed: false,
                layout_encoded: fake_layout_payload(None),
                chunks: Vec::new(),
                pane_mouse_protocols: Vec::new(),
                pane_input_modes: Vec::new(),
            },
        ))
        .unwrap()),
        "attach-layout-state" => ok(bmux_plugin_sdk::encode_service_message(&Ok::<
            _,
            state::AttachStateError,
        >(
            state::AttachLayout {
                session_id: FAKE_SESSION,
                context_id: Some(FAKE_CONTEXT),
                focused_pane_id: FAKE_PANE,
                encoded: fake_layout_payload(Some(false)),
            },
        ))
        .unwrap()),
        // As the server answers for a service no plugin provides.
        _ => Response::Err(ErrorResponse {
            code: bmux_ipc::ErrorCode::NotFound,
            message: format!("no provider for service operation='{operation}'"),
        }),
    }
}

impl FakeAttachServer {
    /// A client connected to a new fake server.
    async fn connect(session: FakeSession) -> (bmux_client::BmuxClient, Self) {
        Self::connect_with_timeout(session, HANG_GUARD).await
    }

    /// A client whose requests time out after `request_timeout`, connected
    /// to a new fake server.
    async fn connect_with_timeout(
        session: FakeSession,
        request_timeout: Duration,
    ) -> (bmux_client::BmuxClient, Self) {
        let (client_stream, server_stream) = switchy_async::io::duplex(1 << 20);
        let operations = Arc::new(Mutex::new(Vec::new()));
        let payloads = Arc::new(Mutex::new(Vec::new()));
        let asked_with = Arc::clone(&payloads);
        let kill = Arc::new(switchy_async::sync::Notify::new());
        let silent = Arc::new(switchy_thread::sync::atomic::AtomicBool::new(false));
        let unanswered = Arc::new(AtomicUsize::new(0));
        let answers = Arc::new(Mutex::new(BTreeMap::<&'static str, FakeAnswer>::new()));
        let scripted = Arc::clone(&answers);
        let (mut requests, writer) = ErasedIpcStream::new(Box::new(server_stream)).into_split();
        let writer: Arc<SharedWriter> = Arc::new(switchy_async::sync::Mutex::new(writer));
        let events = Arc::downgrade(&writer);
        let (seen, killed, mute, ignored) = (
            Arc::clone(&operations),
            Arc::clone(&kill),
            Arc::clone(&silent),
            Arc::clone(&unanswered),
        );
        switchy_async::task::spawn(async move {
            loop {
                let envelope = switchy_async::select! {
                    () = killed.notified() => return,
                    envelope = requests.recv_envelope() => match envelope {
                        Ok(envelope) => envelope,
                        Err(_) => return,
                    },
                };
                if mute.load(Ordering::SeqCst) {
                    ignored.fetch_add(1, Ordering::SeqCst);
                    continue;
                }
                let request: bmux_ipc::Request = bmux_ipc::decode(&envelope.payload).unwrap();
                let response = match request {
                    bmux_ipc::Request::Hello { contract, .. } => agreed(&contract),
                    bmux_ipc::Request::SubscribeEvents => {
                        Response::Ok(ResponsePayload::EventsSubscribed)
                    }
                    bmux_ipc::Request::EnableEventPush => {
                        Response::Ok(ResponsePayload::EventPushEnabled)
                    }
                    bmux_ipc::Request::InvokeService {
                        operation, payload, ..
                    } => {
                        asked_with.lock().unwrap().push(payload);
                        seen.lock().unwrap().push(operation.clone());
                        let answer = scripted.lock().unwrap().get(operation.as_str()).cloned();
                        let usual = || Some(fake_reply(&operation, session));
                        match answer.map_or_else(usual, FakeAnswer::response) {
                            Some(response) => response,
                            None => continue,
                        }
                    }
                    _ => Response::Err(ErrorResponse {
                        code: bmux_ipc::ErrorCode::NotFound,
                        message: "not served by the fake server".to_string(),
                    }),
                };
                if writer
                    .lock()
                    .await
                    .send_envelope(&Envelope::new(
                        envelope.request_id,
                        EnvelopeKind::Response,
                        bmux_ipc::encode(&response).unwrap(),
                    ))
                    .await
                    .is_err()
                {
                    return;
                }
            }
        });
        let client = bmux_client::BmuxClient::connect_with_bridge_stream(
            ErasedIpcStream::new(Box::new(client_stream)),
            request_timeout,
            "attach-reconnect-test",
            Uuid::new_v4(),
            bmux_ipc::compression_policy::ConnectionLocality::Local,
        )
        .await
        .unwrap();
        (
            client,
            Self {
                operations,
                payloads,
                kill,
                silent,
                unanswered,
                answers,
                events,
            },
        )
    }

    /// Answer `operation` like this from now on.
    fn answer(&self, operation: &'static str, answer: FakeAnswer) {
        self.answers.lock().unwrap().insert(operation, answer);
    }

    /// Push output, say when the input barriers change, and have none, nor images: nothing is
    /// polled or tried again.
    fn quiet(&self) {
        use attach_terminal_commands as commands;
        use bmux_pane_runtime_plugin_api::attach_image_contents_v1::PaneImageDeltas;
        use bmux_pane_runtime_plugin_api::attach_paced_frames_v1::PacedFrameSubscription;
        self.answer(
            "subscribe",
            attach_state_reply(PacedFrameSubscription {
                enabled: true,
                stream: 1,
                window: 4,
            }),
        );
        self.barriers(Vec::<commands::InputProducerBarrierV2>::new());
        self.answer(
            "image-deltas",
            attach_state_reply(PaneImageDeltas {
                epoch: Uuid::from_u128(1),
                deltas: Vec::new(),
            }),
        );
    }

    /// Answer reads of the input barriers with these from now on.
    fn barriers(&self, barriers: Vec<attach_terminal_commands::InputProducerBarrierV2>) {
        let barriers = Ok::<_, attach_terminal_commands::AttachCommandError>(barriers);
        self.answer(
            "input-producer-barriers-v2",
            FakeAnswer::Reply(bmux_plugin_sdk::encode_service_message(&barriers).unwrap()),
        );
    }

    /// Say from now on that the pane was split.
    fn has_two_panes(&self) {
        use bmux_pane_runtime_plugin_api::attach_runtime_state as state;
        let panes = [FAKE_PANE, SECOND_PANE];
        self.answer(
            "attach-layout-state",
            attach_state_reply(state::AttachLayout {
                session_id: FAKE_SESSION,
                context_id: Some(FAKE_CONTEXT),
                focused_pane_id: FAKE_PANE,
                encoded: fake_layout_payload_of(&panes, Some(false)),
            }),
        );
        self.answer(
            "attach-snapshot-state",
            attach_state_reply(state::AttachSnapshot {
                session_id: FAKE_SESSION,
                context_id: Some(FAKE_CONTEXT),
                focused_pane_id: FAKE_PANE,
                zoomed: false,
                layout_encoded: fake_layout_payload_of(&panes, None),
                chunks: Vec::new(),
                pane_mouse_protocols: Vec::new(),
                pane_input_modes: Vec::new(),
            }),
        );
    }

    /// A program prints `text` and sets the clipboard to it: the `sequence`th push of output.
    async fn output(&self, sequence: u64, text: &str) {
        use bmux_pane_runtime_plugin_api::attach_paced_frames_v1::PacedFrames;
        use bmux_pane_runtime_plugin_api::attach_runtime_state as state;
        use bmux_terminal_grid::{GridLimits, ReplicaCursor, TerminalGridStream};
        let mut source = TerminalGridStream::new(78, 22, GridLimits::default()).unwrap();
        source.process(text.as_bytes());
        let mut encoded = Vec::new();
        source
            .grid_mut()
            .write_frame_since(ReplicaCursor::default(), 0, &mut encoded);
        let push = PacedFrames {
            stream: 1,
            sequence,
            frames: state::AttachPaneFrames {
                frames: vec![state::PaneFrame {
                    pane_id: FAKE_PANE,
                    sync_update_active: false,
                    sync_updates_ended: 0,
                    encoded,
                    replay_markers: Vec::new(),
                    clipboard_writes: vec![state::PaneClipboardWrite {
                        selection: "c".to_owned(),
                        text: text.to_owned(),
                    }],
                }],
                frames_still_pending: false,
            },
        };
        self.publish(
            bmux_pane_runtime_plugin_api::PACED_FRAME_PUSH_KIND,
            bmux_ipc::encode(&push).unwrap(),
        )
        .await;
    }

    /// Send the client a pane runtime event.
    async fn announce(&self, event: pane_events::PaneEvent) {
        self.publish(
            pane_events::EVENT_KIND.as_str(),
            serde_json::to_vec(&event).unwrap(),
        )
        .await;
    }

    /// Send the client a plugin's event.
    async fn publish(&self, kind: &str, payload: Vec<u8>) {
        let event = bmux_ipc::Event::PluginBusEvent {
            kind: kind.to_string(),
            payload,
        };
        let writer = self.events.upgrade().expect("an open connection");
        writer
            .lock()
            .await
            .send_envelope(&Envelope::new(
                0,
                EnvelopeKind::Event,
                bmux_ipc::encode(&event).unwrap(),
            ))
            .await
            .unwrap();
    }

    /// What `operation` was asked with, each time.
    fn asked<T: serde::de::DeserializeOwned>(&self, operation: &str) -> Vec<T> {
        let operations = self.operations.lock().unwrap().clone();
        operations
            .iter()
            .zip(self.payloads.lock().unwrap().iter())
            .filter(|(served, _)| *served == operation)
            .map(|(_, payload)| bmux_plugin_sdk::decode_service_message(payload).unwrap())
            .collect()
    }

    /// The input panes were sent, message by message, whether or not it was taken.
    fn inputs(&self) -> Vec<(Uuid, Vec<u8>)> {
        use bmux_pane_runtime_plugin_api::pane_runtime_partial_input_v1::client::WriteSomeRequest;
        let operations = self.operations.lock().unwrap().clone();
        let payloads = self.payloads.lock().unwrap();
        operations
            .iter()
            .zip(payloads.iter())
            .filter_map(|(operation, payload)| match operation.as_str() {
                "pane-direct-input" => {
                    let request: pane_commands::client::PaneDirectInputRequest =
                        bmux_plugin_sdk::decode_service_message(payload).unwrap();
                    Some((request.pane_id, request.data))
                }
                "write-some" if self.answers.lock().unwrap().contains_key("write-some") => {
                    let request: WriteSomeRequest =
                        bmux_plugin_sdk::decode_service_message(payload).unwrap();
                    Some((request.pane_id, request.data))
                }
                _ => None,
            })
            .collect()
    }

    fn served(&self, operation: &str) -> usize {
        self.operations
            .lock()
            .unwrap()
            .iter()
            .filter(|served| *served == operation)
            .count()
    }
}

/// Wait (in real time) until `condition` holds.
pub(super) async fn eventually(what: &str, condition: impl FnMut() -> bool) {
    bmux_test_support::wait::until_async(what, condition, || {
        switchy_async::time::sleep(bmux_test_support::wait::POLL_INTERVAL)
    })
    .await;
}

fn fast_reconnect_policy() -> super::super::reconnect::ReconnectPolicy {
    super::super::reconnect::ReconnectPolicy {
        backoff: super::super::reconnect::ReconnectBackoff::fixed(
            Duration::from_millis(20),
            Duration::from_millis(40),
        ),
        ..super::super::reconnect::ReconnectPolicy::UNTIL_QUIT
    }
}

/// The servers a reconnecting test attachment connects to, in order: each
/// connect takes the next (an empty slot refuses the connection).
type ServerSlots =
    Arc<Mutex<VecDeque<Option<(FakeSession, Arc<Mutex<Option<FakeAttachServer>>>)>>>>;

fn scripted_reconnect(slots: ServerSlots) -> super::super::reconnect::AttachReconnect {
    super::super::reconnect::AttachReconnect::new(move |_| {
        let slot = slots.lock().unwrap().pop_front().flatten();
        async move {
            let Some((session, server)) = slot else {
                bmux_error::bail!("connection refused");
            };
            let (client, fake) = FakeAttachServer::connect(session).await;
            *server.lock().unwrap() = Some(fake);
            Ok(client.into())
        }
    })
    .with_policy(fast_reconnect_policy())
}

fn screen(handle: &HeadlessAttachTerminalHandle) -> String {
    handle.output_screen_text(80, 24)
}

/// Who typed while the connection was lost is told that it went nowhere.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn typing_while_the_connection_is_lost_is_said_to_be_dropped() {
    let (client, first) = FakeAttachServer::connect(FakeSession::Present).await;
    // Nothing answers until something was typed.
    let slots: ServerSlots = Arc::new(Mutex::new(VecDeque::new()));
    let (mut terminal, handle) = HeadlessAttachTerminal::new(80, 24);
    let reconnect = scripted_reconnect(Arc::clone(&slots));
    let attach = switchy_async::task::spawn(async move {
        run_session_attach_with_terminal_reconnecting(
            client,
            Some(&FAKE_SESSION.to_string()),
            None,
            false,
            None,
            &mut terminal,
            Some(BmuxConfig::default()),
            None,
            None,
            Some(reconnect),
        )
        .await
    });
    eventually("the first hydrate", || {
        first.served("attach-snapshot-state") > 0
    })
    .await;
    first.kill.notify_one();
    eventually("the reconnecting banner", || {
        screen(&handle).contains("connection lost — reconnecting")
    })
    .await;
    handle
        .send_event(Event::Key(KeyEvent::new(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
        )))
        .unwrap();
    let second = Arc::new(Mutex::new(None::<FakeAttachServer>));
    slots
        .lock()
        .unwrap()
        .push_back(Some((FakeSession::Present, Arc::clone(&second))));
    eventually("the notice", || {
        screen(&handle).contains("reconnected; what you typed meanwhile was not sent")
    })
    .await;
    assert!(!attach.is_finished());
    attach.abort();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)] // One attachment's whole outage, step by step.
async fn a_lost_connection_reconnects_in_place_and_rehydrates_the_view() {
    let (client, first) = FakeAttachServer::connect(FakeSession::Present).await;
    let second = Arc::new(Mutex::new(None::<FakeAttachServer>));
    let third = Arc::new(Mutex::new(None::<FakeAttachServer>));
    // The first reconnect attempt is refused; the second reaches a server.
    let slots: ServerSlots = Arc::new(Mutex::new(VecDeque::from([
        None,
        Some((FakeSession::Present, Arc::clone(&second))),
        Some((FakeSession::Present, Arc::clone(&third))),
    ])));
    let (inner, handle) = HeadlessAttachTerminal::new(80, 24);
    let restored = Arc::new(AtomicUsize::new(0));
    let mut terminal = CountingTerminal {
        inner,
        restored: Arc::clone(&restored),
    };
    let reconnect = scripted_reconnect(Arc::clone(&slots));
    let attach = switchy_async::task::spawn(async move {
        run_session_attach_with_terminal_reconnecting(
            client,
            Some(&FAKE_SESSION.to_string()),
            None,
            false,
            None,
            &mut terminal,
            Some(BmuxConfig::default()),
            None,
            None,
            Some(reconnect),
        )
        .await
    });

    eventually("the first hydrate", || {
        first.served("attach-snapshot-state") > 0
    })
    .await;
    first.kill.notify_one();
    eventually("the reconnecting banner", || {
        screen(&handle).contains("connection lost — reconnecting")
    })
    .await;
    assert_eq!(
        restored.load(Ordering::SeqCst),
        0,
        "attach mode kept while reconnecting"
    );
    // Typed on as the connection is lost: dropped (nothing to send it to), the letters of the
    // banner's keys too.
    for character in "dxq".chars() {
        handle
            .send_event(Event::Key(KeyEvent::new(
                KeyCode::Char(character),
                KeyModifiers::NONE,
            )))
            .unwrap();
    }

    // Re-admitted on the new connection, then rebuilt from the server.
    eventually("the rehydrate on the new connection", || {
        second
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|server| server.served("attach-snapshot-state") > 0)
    })
    .await;
    for operation in [
        "current-client",
        "attach-context",
        "attach-open",
        "attach-set-viewport",
    ] {
        let served = second.lock().unwrap().as_ref().unwrap().served(operation);
        assert!(served > 0, "{operation} on the new connection");
    }
    eventually("the banner replaced by a full frame", || {
        !screen(&handle).contains("connection lost")
    })
    .await;
    assert!(!attach.is_finished(), "the attach loop keeps running");
    assert_eq!(restored.load(Ordering::SeqCst), 0);

    // Lost again: q while reconnecting leaves cleanly, restoring the terminal.
    second.lock().unwrap().as_ref().unwrap().kill.notify_one();
    eventually("the reconnecting banner again", || {
        screen(&handle).contains("connection lost — reconnecting")
    })
    .await;
    // Nothing to reconnect to this time.
    slots.lock().unwrap().clear();
    switchy_async::time::sleep(super::super::connection_banner::BANNER_SEEN).await;
    handle
        .send_event(Event::Key(KeyEvent::new(
            KeyCode::Char('q'),
            KeyModifiers::NONE,
        )))
        .unwrap();
    let outcome = switchy_async::time::timeout(HANG_GUARD, attach)
        .await
        .expect("q ends the attachment")
        .unwrap()
        .expect("a clean exit");
    assert_eq!(outcome.exit_reason, AttachExitReason::Quit);
    assert_eq!(outcome.status_code, 0);
    assert!(
        restored.load(Ordering::SeqCst) >= 1,
        "the terminal is restored on exit"
    );
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_gone_after_reconnecting_ends_the_attachment_cleanly() {
    let (client, first) = FakeAttachServer::connect(FakeSession::Present).await;
    let second = Arc::new(Mutex::new(None::<FakeAttachServer>));
    let third = Arc::new(Mutex::new(None::<FakeAttachServer>));
    // Gone on two reconnects in a row: one answer alone is not proof.
    let slots: ServerSlots = Arc::new(Mutex::new(VecDeque::from([
        Some((FakeSession::Gone, Arc::clone(&second))),
        Some((FakeSession::Gone, Arc::clone(&third))),
    ])));
    let (inner, _handle) = HeadlessAttachTerminal::new(80, 24);
    let restored = Arc::new(AtomicUsize::new(0));
    let mut terminal = CountingTerminal {
        inner,
        restored: Arc::clone(&restored),
    };
    let reconnect = scripted_reconnect(slots);
    let attach = switchy_async::task::spawn(async move {
        run_session_attach_with_terminal_reconnecting(
            client,
            Some(&FAKE_SESSION.to_string()),
            None,
            false,
            None,
            &mut terminal,
            Some(BmuxConfig::default()),
            None,
            None,
            Some(reconnect),
        )
        .await
    });
    eventually("the first hydrate", || {
        first.served("attach-snapshot-state") > 0
    })
    .await;
    first.kill.notify_one();
    let outcome = switchy_async::time::timeout(HANG_GUARD, attach)
        .await
        .expect("a gone session ends the attachment")
        .unwrap()
        .expect("a clean exit");
    assert_eq!(outcome.exit_reason, AttachExitReason::SessionGone);
    assert_eq!(outcome.status_code, 0);
    assert_eq!(
        attach_exit_message(outcome.exit_reason),
        Some("tab no longer exists — attach ended")
    );
    assert!(restored.load(Ordering::SeqCst) >= 1);
}

// ── Native provider reopen ──────────────────────────────────────────────

/// A provider session that delivers scripted events, then waits.
#[derive(Debug)]
struct ScriptedProviderSession {
    events: VecDeque<Result<AttachProviderEvent, bmux_client::AttachSessionError>>,
}

impl ScriptedProviderSession {
    fn boxed(
        events: impl IntoIterator<Item = Result<AttachProviderEvent, bmux_client::AttachSessionError>>,
    ) -> Box<dyn AttachSession> {
        Box::new(Self {
            events: events.into_iter().collect(),
        })
    }
}

impl AttachSession for ScriptedProviderSession {
    fn initial_snapshot(
        &mut self,
    ) -> bmux_client::AttachSessionFuture<'_, bmux_client::AttachProviderSnapshot> {
        Box::pin(async { Ok(empty_provider_snapshot()) })
    }

    fn next_event(&mut self) -> bmux_client::AttachSessionFuture<'_, AttachProviderEvent> {
        let event = self.events.pop_front();
        Box::pin(async move {
            match event {
                Some(event) => event,
                None => std::future::pending().await,
            }
        })
    }

    fn send_input(
        &mut self,
        _input: AttachProviderInput,
    ) -> bmux_client::AttachSessionFuture<'_, bmux_client::AttachProviderAck> {
        Box::pin(async { Err(bmux_client::AttachSessionError::Detached) })
    }

    fn update_viewport(
        &mut self,
        _viewport: AttachProviderViewport,
    ) -> bmux_client::AttachSessionFuture<'_, bmux_client::AttachProviderAck> {
        Box::pin(async {
            Ok(bmux_client::AttachProviderAck {
                command_id: None,
                accepted: true,
                message: None,
            })
        })
    }

    fn execute_action(
        &mut self,
        _action: bmux_client::AttachProviderAction,
    ) -> bmux_client::AttachSessionFuture<'_, bmux_client::AttachProviderAck> {
        Box::pin(async { Err(bmux_client::AttachSessionError::Detached) })
    }

    fn detach(&mut self) -> bmux_client::AttachSessionFuture<'_, bmux_client::AttachDetachOutcome> {
        Box::pin(async { Ok(bmux_client::AttachDetachOutcome::Detached) })
    }
}

/// The resume states a provider was asked to reopen from, and when.
type ReopenRequests = Arc<
    Mutex<
        Vec<(
            Option<bmux_client::AttachResumeState>,
            switchy_async::time::Instant,
        )>,
    >,
>;

/// Reopens with each scripted session in turn, recording the resume state
/// it was asked to resume from and when.
fn scripted_reopen(
    sessions: Vec<Box<dyn AttachSession>>,
    asked: ReopenRequests,
) -> super::super::reconnect::ProviderReopen {
    let sessions = Arc::new(Mutex::new(VecDeque::from(sessions)));
    super::super::reconnect::ProviderReopen::new(move |_, resume| {
        asked
            .lock()
            .unwrap()
            .push((resume, switchy_async::time::Instant::now()));
        let session = sessions.lock().unwrap().pop_front();
        async move { session.ok_or_else(|| bmux_error::err!("provider unreachable")) }
    })
    .with_policy(fast_reconnect_policy())
}

#[switchy_async::test(start_paused = true)]
async fn a_recoverable_provider_disconnect_reopens_after_the_wait_it_asked_for() {
    let (inner, _handle) = HeadlessAttachTerminal::new(80, 24);
    let restored = Arc::new(AtomicUsize::new(0));
    let mut terminal = CountingTerminal {
        inner,
        restored: Arc::clone(&restored),
    };
    let asked = Arc::new(Mutex::new(Vec::new()));
    let started = switchy_async::time::Instant::now();
    let outcome = run_native_attach_session_with_terminal(
        ScriptedProviderSession::boxed([Ok(AttachProviderEvent::Disconnected(
            bmux_client::AttachProviderDisconnect {
                recoverable: true,
                reason: "relay restarting".into(),
                resume: None,
                retry_after_ms: Some(750),
            },
        ))]),
        &mut terminal,
        Some(scripted_reopen(
            vec![ScriptedProviderSession::boxed([Ok(
                AttachProviderEvent::Detached,
            )])],
            Arc::clone(&asked),
        )),
    )
    .await
    .expect("the reopened provider detached cleanly");
    assert_eq!(outcome.exit_reason, AttachExitReason::Detached);
    let asked = std::mem::take(&mut *asked.lock().unwrap());
    assert_eq!(asked.len(), 1);
    let (resume, at) = &asked[0];
    assert!(resume.is_some(), "resumes from the validated view");
    assert!(
        *at - started >= Duration::from_millis(750),
        "waited as asked"
    );
    assert_eq!(
        restored.load(Ordering::SeqCst),
        1,
        "restored once, at the end"
    );
}

#[switchy_async::test(start_paused = true)]
async fn a_provider_transport_loss_resumes_and_a_continuity_break_starts_fresh() {
    let (inner, _handle) = HeadlessAttachTerminal::new(80, 24);
    let mut terminal = CountingTerminal {
        inner,
        restored: Arc::new(AtomicUsize::new(0)),
    };
    let asked = Arc::new(Mutex::new(Vec::new()));
    let outcome = run_native_attach_session_with_terminal(
        ScriptedProviderSession::boxed([Err(bmux_client::AttachSessionError::Provider {
            reason: "transport closed".into(),
        })]),
        &mut terminal,
        Some(scripted_reopen(
            vec![
                ScriptedProviderSession::boxed([Err(
                    bmux_client::AttachSessionError::SequenceGap {
                        expected: 2,
                        actual: 9,
                    },
                )]),
                ScriptedProviderSession::boxed([Ok(AttachProviderEvent::Detached)]),
            ],
            Arc::clone(&asked),
        )),
    )
    .await
    .expect("reopened twice, then detached");
    assert_eq!(outcome.exit_reason, AttachExitReason::Detached);
    let resumes: Vec<bool> = asked
        .lock()
        .unwrap()
        .iter()
        .map(|(resume, _)| resume.is_some())
        .collect();
    assert_eq!(resumes, [true, false]);
}

/// A view of two panes that focuses `focused`, records the actions it is asked for, refuses
/// every viewport, and ends with `end`.
#[derive(Debug)]
struct TwoPaneSession {
    focused: Uuid,
    actions: Arc<Mutex<Vec<bmux_client::AttachProviderAction>>>,
    end: Option<AttachProviderEvent>,
}

const LEFT_PANE: Uuid = Uuid::from_u128(1);
const RIGHT_PANE: Uuid = Uuid::from_u128(2);

/// The stream of a pane that shows nothing.
fn blank_pane_stream(pane_id: Uuid) -> bmux_client::AttachStreamSnapshot {
    let mut frame = Vec::new();
    let next =
        bmux_terminal_grid::TerminalGrid::new(40, 24, bmux_terminal_grid::GridLimits::default())
            .unwrap()
            .write_frame_since(bmux_terminal_grid::ReplicaCursor::default(), 0, &mut frame)
            .next;
    bmux_client::AttachStreamSnapshot {
        cursor: AttachStreamCursor {
            stream_id: bmux_client::AttachStreamId::new(format!("pane:{pane_id}")).unwrap(),
            surface_id: pane_id,
            generation: 1,
            offset: next.epoch,
        },
        sync_update_active: false,
        frame,
    }
}

impl AttachSession for TwoPaneSession {
    fn initial_snapshot(
        &mut self,
    ) -> bmux_client::AttachSessionFuture<'_, bmux_client::AttachProviderSnapshot> {
        use bmux_attach_layout_protocol::{
            AttachFocusTarget, AttachLayer, AttachRect, AttachSurface, AttachSurfaceKind,
        };
        let mut snapshot = empty_provider_snapshot();
        snapshot.scene.focus = AttachFocusTarget::Pane {
            pane_id: self.focused,
        };
        snapshot.scene.surfaces = [(LEFT_PANE, 0), (RIGHT_PANE, 40)]
            .map(|(id, x)| {
                let rect = AttachRect {
                    x,
                    y: 0,
                    w: 40,
                    h: 24,
                };
                AttachSurface {
                    id,
                    kind: AttachSurfaceKind::Pane,
                    layer: AttachLayer::Pane,
                    z: 0,
                    rect,
                    content_rect: rect,
                    interactive_regions: Vec::new(),
                    opaque: true,
                    visible: true,
                    accepts_input: true,
                    cursor_owner: id == self.focused,
                    pane_id: Some(id),
                }
            })
            .to_vec();
        snapshot.streams = [LEFT_PANE, RIGHT_PANE].map(blank_pane_stream).to_vec();
        snapshot.resume.streams = snapshot
            .streams
            .iter()
            .map(|stream| stream.cursor.clone())
            .collect();
        Box::pin(async move { Ok(snapshot) })
    }

    fn next_event(&mut self) -> bmux_client::AttachSessionFuture<'_, AttachProviderEvent> {
        let end = self.end.take();
        Box::pin(async move {
            match end {
                Some(end) => Ok(end),
                None => std::future::pending().await,
            }
        })
    }

    fn send_input(
        &mut self,
        _input: AttachProviderInput,
    ) -> bmux_client::AttachSessionFuture<'_, bmux_client::AttachProviderAck> {
        Box::pin(async { Err(bmux_client::AttachSessionError::Detached) })
    }

    fn update_viewport(
        &mut self,
        _viewport: AttachProviderViewport,
    ) -> bmux_client::AttachSessionFuture<'_, bmux_client::AttachProviderAck> {
        Box::pin(async move {
            Ok(bmux_client::AttachProviderAck {
                command_id: None,
                accepted: false,
                message: None,
            })
        })
    }

    fn execute_action(
        &mut self,
        action: bmux_client::AttachProviderAction,
    ) -> bmux_client::AttachSessionFuture<'_, bmux_client::AttachProviderAck> {
        let command_id = Some(action.command_id.clone());
        self.actions.lock().unwrap().push(action);
        Box::pin(async move {
            Ok(bmux_client::AttachProviderAck {
                command_id,
                accepted: true,
                message: None,
            })
        })
    }

    fn detach(&mut self) -> bmux_client::AttachSessionFuture<'_, bmux_client::AttachDetachOutcome> {
        Box::pin(async { Ok(bmux_client::AttachDetachOutcome::Detached) })
    }
}

/// A reopened view that focuses another pane is asked to focus the one typed input went to,
/// and neither view ends over a viewport it refuses.
#[switchy_async::test(start_paused = true)]
async fn a_reopened_view_puts_the_focus_back() {
    let (mut terminal, _handle) = HeadlessAttachTerminal::new(80, 24);
    let actions = Arc::new(Mutex::new(Vec::new()));
    let session = |focused, end| -> Box<dyn AttachSession> {
        Box::new(TwoPaneSession {
            focused,
            actions: Arc::clone(&actions),
            end: Some(end),
        })
    };
    let lost = AttachProviderEvent::Disconnected(bmux_client::AttachProviderDisconnect {
        recoverable: true,
        reason: "ingress restarting".into(),
        resume: None,
        retry_after_ms: None,
    });
    let outcome = run_native_attach_session_with_terminal(
        session(RIGHT_PANE, lost),
        &mut terminal,
        Some(scripted_reopen(
            vec![session(LEFT_PANE, AttachProviderEvent::Detached)],
            Arc::new(Mutex::new(Vec::new())),
        )),
    )
    .await
    .expect("reopened, then detached");
    assert_eq!(outcome.exit_reason, AttachExitReason::Detached);
    let asked: Vec<_> = actions
        .lock()
        .unwrap()
        .iter()
        .map(|action| (action.action.clone(), action.arguments.clone()))
        .collect();
    assert_eq!(asked, [("focus".to_string(), vec![RIGHT_PANE.to_string()])]);
}

/// What a [`LosableSession`] says to typed input.
#[derive(Clone, Copy, Debug)]
enum TypingAnswer {
    /// It arrived, after this long.
    ArrivesAfter(Duration),
    /// Its pane was told that it was refused.
    Refused,
    /// The request failed without an answer.
    Unanswered,
}

/// A view of two panes whose connection is lost when the test says so.
#[derive(Debug)]
struct LosableSession {
    view: TwoPaneSession,
    lose: Arc<switchy_async::sync::Notify>,
    /// The answers to typed input, in order; the last one goes on.
    answers: VecDeque<TypingAnswer>,
    sent: Arc<AtomicUsize>,
}

impl AttachSession for LosableSession {
    fn initial_snapshot(
        &mut self,
    ) -> bmux_client::AttachSessionFuture<'_, bmux_client::AttachProviderSnapshot> {
        self.view.initial_snapshot()
    }

    fn next_event(&mut self) -> bmux_client::AttachSessionFuture<'_, AttachProviderEvent> {
        Box::pin(async {
            self.lose.notified().await;
            Err(bmux_client::AttachSessionError::Provider {
                reason: "transport closed".into(),
            })
        })
    }

    fn send_input(
        &mut self,
        _input: AttachProviderInput,
    ) -> bmux_client::AttachSessionFuture<'_, bmux_client::AttachProviderAck> {
        let answer = if self.answers.len() > 1 {
            self.answers.pop_front()
        } else {
            self.answers.front().copied()
        };
        Box::pin(async move {
            let accepted = match answer.expect("an answer to typed input") {
                TypingAnswer::ArrivesAfter(wait) => {
                    switchy_async::time::sleep(wait).await;
                    true
                }
                TypingAnswer::Refused => false,
                TypingAnswer::Unanswered => {
                    self.sent.fetch_add(1, Ordering::SeqCst);
                    return Err(bmux_client::AttachSessionError::Provider {
                        reason: "transport closed".into(),
                    });
                }
            };
            self.sent.fetch_add(1, Ordering::SeqCst);
            Ok(bmux_client::AttachProviderAck {
                command_id: None,
                accepted,
                message: None,
            })
        })
    }

    fn update_viewport(
        &mut self,
        viewport: AttachProviderViewport,
    ) -> bmux_client::AttachSessionFuture<'_, bmux_client::AttachProviderAck> {
        self.view.update_viewport(viewport)
    }

    fn execute_action(
        &mut self,
        action: bmux_client::AttachProviderAction,
    ) -> bmux_client::AttachSessionFuture<'_, bmux_client::AttachProviderAck> {
        self.view.execute_action(action)
    }

    fn detach(&mut self) -> bmux_client::AttachSessionFuture<'_, bmux_client::AttachDetachOutcome> {
        self.view.detach()
    }
}

/// An attachment to a provider whose connection is lost and comes back when the test says so.
struct LosableAttachment {
    handle: HeadlessAttachTerminalHandle,
    lose: Arc<switchy_async::sync::Notify>,
    sent: Arc<AtomicUsize>,
    reopened: Arc<Mutex<VecDeque<Box<dyn AttachSession>>>>,
    attach: switchy_async::task::JoinHandle<bmux_error::Result<AttachRunOutcome>>,
}

impl LosableAttachment {
    fn session(&self, answers: &[TypingAnswer]) -> Box<dyn AttachSession> {
        Self::view(&self.lose, &self.sent, answers)
    }

    fn view(
        lose: &Arc<switchy_async::sync::Notify>,
        sent: &Arc<AtomicUsize>,
        answers: &[TypingAnswer],
    ) -> Box<dyn AttachSession> {
        Box::new(LosableSession {
            view: TwoPaneSession {
                focused: LEFT_PANE,
                actions: Arc::default(),
                end: None,
            },
            lose: Arc::clone(lose),
            answers: answers.iter().copied().collect(),
            sent: Arc::clone(sent),
        })
    }

    fn start(answers: &[TypingAnswer]) -> Self {
        let (mut terminal, handle) = HeadlessAttachTerminal::new(80, 24);
        let (lose, sent) = (Arc::default(), Arc::default());
        let first = Self::view(&lose, &sent, answers);
        let reopened: Arc<Mutex<VecDeque<Box<dyn AttachSession>>>> = Arc::default();
        let sessions = Arc::clone(&reopened);
        let reopen = super::super::reconnect::ProviderReopen::new(move |_, _| {
            let session = sessions.lock().unwrap().pop_front();
            async move { session.ok_or_else(|| bmux_error::err!("provider unreachable")) }
        })
        .with_policy(fast_reconnect_policy());
        let attach = switchy_async::task::spawn(async move {
            run_native_attach_session_with_terminal(first, &mut terminal, Some(reopen)).await
        });
        Self {
            handle,
            lose,
            sent,
            reopened,
            attach,
        }
    }

    fn type_key(&self, key: char) {
        self.handle
            .send_event(Event::Key(KeyEvent::new(
                KeyCode::Char(key),
                KeyModifiers::NONE,
            )))
            .unwrap();
    }

    /// Types `key` and waits until the provider dealt with it.
    async fn types(&self, key: char) {
        let before = self.sent.load(Ordering::SeqCst);
        self.type_key(key);
        eventually("the key's send", || {
            self.sent.load(Ordering::SeqCst) > before
        })
        .await;
    }

    async fn loses_its_connection(&self) {
        self.lose.notify_one();
        eventually("the reconnecting banner", || {
            screen(&self.handle).contains("connection lost")
        })
        .await;
    }

    /// The connection comes back: what the view then says on its top row.
    async fn comes_back(&self) -> String {
        let answers = [TypingAnswer::ArrivesAfter(Duration::ZERO)];
        self.reopened
            .lock()
            .unwrap()
            .push_back(self.session(&answers));
        eventually("the view", || {
            !screen(&self.handle).contains("connection lost")
        })
        .await;
        self.top_row()
    }

    fn top_row(&self) -> String {
        let screen = screen(&self.handle);
        screen.lines().next().unwrap_or_default().trim().to_owned()
    }
}

impl Drop for LosableAttachment {
    fn drop(&mut self) {
        self.attach.abort();
    }
}

/// A view without a status line says for a while, over its top row, that keys typed while its
/// connection was lost went nowhere.
#[switchy_async::test(start_paused = true)]
async fn a_reopened_provider_view_says_that_typed_keys_were_dropped() {
    let attached = LosableAttachment::start(&[TypingAnswer::ArrivesAfter(Duration::ZERO)]);
    attached.types('a').await;
    attached.loses_its_connection().await;
    attached.type_key('x');
    switchy_async::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        attached.comes_back().await,
        "reconnected; what you typed meanwhile was not sent"
    );
    // Lost again while it still says so: it is said again.
    attached.loses_its_connection().await;
    assert_eq!(
        attached.comes_back().await,
        "reconnected; what you typed meanwhile was not sent"
    );
    // It hides nothing for good, and typing goes on.
    switchy_async::time::sleep(Duration::from_secs(9)).await;
    assert_eq!(attached.top_row(), "");
    attached.types('b').await;
    attached.loses_its_connection().await;
    assert_eq!(attached.comes_back().await, "");
}

/// Keys whose send got no answer before the connection was lost may be gone, and the view says so.
#[switchy_async::test(start_paused = true)]
async fn a_reopened_provider_view_says_that_the_last_keys_may_be_lost() {
    let attached = LosableAttachment::start(&[TypingAnswer::Unanswered]);
    attached.types('a').await;
    attached.loses_its_connection().await;
    assert_eq!(
        attached.comes_back().await,
        "reconnected; what you typed last may not have arrived"
    );

    let attached = LosableAttachment::start(&[TypingAnswer::Unanswered]);
    attached.types('a').await;
    attached.loses_its_connection().await;
    attached.type_key('x');
    switchy_async::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        attached.comes_back().await,
        "reconnected; what you typed meanwhile was not sent, the keys before may be lost"
    );
}

/// Nothing is said of keys that arrived, however long that took, nor of those a pane already
/// shows as refused, nor of a failed send that the connection outlived.
#[switchy_async::test(start_paused = true)]
async fn a_reopened_provider_view_says_nothing_when_nothing_was_lost() {
    let at_once = TypingAnswer::ArrivesAfter(Duration::ZERO);
    let late = TypingAnswer::ArrivesAfter(Duration::from_secs(4));
    for answers in [
        &[at_once][..],
        &[late],
        &[TypingAnswer::Refused],
        &[TypingAnswer::Unanswered, at_once],
    ] {
        let attached = LosableAttachment::start(answers);
        for key in ['a', 'b'] {
            attached.type_key(key);
            // While it waits, too.
            switchy_async::time::sleep(Duration::from_secs(1)).await;
            assert_eq!(attached.top_row(), "", "{answers:?}");
        }
        eventually("both sends", || attached.sent.load(Ordering::SeqCst) >= 2).await;
        attached.loses_its_connection().await;
        assert_eq!(attached.comes_back().await, "", "{answers:?}");
    }
    // Nothing typed at all.
    let attached = LosableAttachment::start(&[at_once]);
    attached.loses_its_connection().await;
    assert_eq!(attached.comes_back().await, "");
}

/// What the observer's latest frame shows, row by row.
fn observed_text(observer: &super::super::observer::AttachObserver) -> String {
    observer.latest().map_or_else(String::new, |snapshot| {
        let buffer = snapshot.prepared.buffer();
        (0..24)
            .filter_map(|row| buffer.row_symbols(row))
            .collect::<Vec<_>>()
            .join("\n")
    })
}

/// A host that only presents frames (headless, native) shows the
/// reconnecting banner in a frame, and reconnects in place like a terminal.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_presentation_only_view_reconnects_in_place_with_the_banner_in_a_frame() {
    let (client, first) = FakeAttachServer::connect(FakeSession::Present).await;
    let second = Arc::new(Mutex::new(None::<FakeAttachServer>));
    let slots: ServerSlots = Arc::new(Mutex::new(VecDeque::from([
        None,
        Some((FakeSession::Present, Arc::clone(&second))),
    ])));
    let (mut driver, viewport) =
        super::super::headless::headless_attach_channel(TerminalGeometry { cols: 80, rows: 24 })
            .unwrap();
    let (publisher, observer) = super::super::observer::attach_observer_channel();
    let reconnect = scripted_reconnect(Arc::clone(&slots));
    let attach = switchy_async::task::spawn(async move {
        run_session_attach_with_terminal_reconnecting(
            client,
            Some(&FAKE_SESSION.to_string()),
            None,
            false,
            None,
            &mut driver,
            Some(BmuxConfig::default()),
            None,
            Some(publisher),
            Some(reconnect),
        )
        .await
    });
    eventually("the first hydrate", || {
        first.served("attach-snapshot-state") > 0
    })
    .await;
    first.kill.notify_one();
    eventually("the reconnecting banner in a frame", || {
        observed_text(&observer).contains("connection lost")
    })
    .await;
    eventually("the rehydrate on the new connection", || {
        second
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|server| server.served("attach-snapshot-state") > 0)
    })
    .await;
    eventually("the banner taken down", || {
        !observed_text(&observer).contains("connection lost")
    })
    .await;
    assert!(!attach.is_finished(), "the attach loop keeps running");
    viewport.close();
    let outcome = switchy_async::time::timeout(HANG_GUARD, attach)
        .await
        .expect("closing the view ends the attachment")
        .unwrap()
        .expect("a clean exit");
    assert_eq!(outcome.exit_reason, AttachExitReason::Detached);
}

/// A server refuses an observer all but a few calls, for as long as it is attached. The observer
/// repeats none of them, and does not ask for the input barriers at all: it has no input.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_observer_repeats_no_refused_call() {
    let (client, server) = FakeAttachServer::connect(FakeSession::Present).await;
    server.answer(
        "observer-grant",
        FakeAnswer::Reply(
            bmux_plugin_sdk::encode_service_message(&Ok::<
                _,
                attach_terminal_commands::AttachCommandError,
            >(
                attach_terminal_commands::AttachGrant {
                    token: Uuid::new_v4(),
                    session_id: FAKE_SESSION,
                    context_id: Some(FAKE_CONTEXT),
                    expires_epoch_ms: u64::MAX,
                },
            ))
            .unwrap(),
        ),
    );
    server.answer(
        "observer-open",
        FakeAnswer::Reply(
            bmux_plugin_sdk::encode_service_message(&Ok::<
                _,
                attach_terminal_commands::AttachCommandError,
            >(
                attach_terminal_commands::AttachReady {
                    session_id: FAKE_SESSION,
                    context_id: Some(FAKE_CONTEXT),
                    can_write: false,
                },
            ))
            .unwrap(),
        ),
    );
    server.answer("input-producer-barriers-v2", FakeAnswer::Refuse);
    let (mut driver, viewport) =
        super::super::headless::headless_attach_channel(TerminalGeometry { cols: 80, rows: 24 })
            .unwrap();
    driver.observe_only = true;
    let (publisher, _observer) = super::super::observer::attach_observer_channel();
    let attach = switchy_async::task::spawn(async move {
        run_session_attach_with_terminal_reconnecting(
            client,
            Some(&FAKE_SESSION.to_string()),
            None,
            false,
            None,
            &mut driver,
            Some(BmuxConfig::default()),
            None,
            Some(publisher),
            None,
        )
        .await
    });
    eventually("the first hydrate", || {
        server.served("attach-snapshot-state") > 0
    })
    .await;
    switchy_async::time::sleep(Duration::from_secs(1)).await;
    server.operations.lock().unwrap().clear();
    switchy_async::time::sleep(Duration::from_secs(5)).await;
    assert!(!attach.is_finished(), "the observer stays attached");
    let mut asked = BTreeMap::<String, usize>::new();
    for operation in server.operations.lock().unwrap().iter() {
        *asked.entry(operation.clone()).or_default() += 1;
    }
    println!("asked in 5 s: {asked:?}");
    assert_eq!(asked.get("input-producer-barriers-v2"), None);
    assert!(asked.values().all(|times| *times <= 5), "{asked:?}");
    viewport.close();
    switchy_async::time::timeout(HANG_GUARD, attach)
        .await
        .expect("closing the view ends the attachment")
        .unwrap()
        .expect("a clean exit");
}

/// A transport connector for one fake server, so its client is
/// connector-backed (remote) like a paired host's.
struct FakeRemoteConnector(Mutex<Option<bmux_client::BmuxClient>>);

impl std::fmt::Debug for FakeRemoteConnector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FakeRemoteConnector")
    }
}

impl bmux_client::TransportConnector for FakeRemoteConnector {
    fn supports(&self, target: &str) -> bool {
        target == "fake-remote"
    }

    fn connect<'a>(
        &'a self,
        _target: &'a str,
        _client_name: &'static str,
    ) -> bmux_client::TransportConnectFuture<'a> {
        let client = self.0.lock().unwrap().take();
        Box::pin(async move {
            client.ok_or_else(|| ClientError::Local("fake remote already connected".into()))
        })
    }
}

// Paused time: the 300 ms request timeout elapses only while every task is
// idle, so it fires when the path really is silent, never because a loaded
// machine answered a live request late.
#[switchy_async::test(start_paused = true)]
async fn a_remote_link_that_goes_silent_reconnects_in_place() {
    let (client, first) =
        FakeAttachServer::connect_with_timeout(FakeSession::Present, Duration::from_millis(300))
            .await;
    let registry = Arc::new(bmux_client::TransportConnectorRegistry::new());
    let _registration = registry.register(Arc::new(FakeRemoteConnector(Mutex::new(Some(client)))));
    let client = registry
        .connect("fake-remote", "attach-reconnect-test")
        .await
        .unwrap();
    assert!(!client.is_local_transport());
    let second = Arc::new(Mutex::new(None::<FakeAttachServer>));
    let slots: ServerSlots = Arc::new(Mutex::new(VecDeque::from([Some((
        FakeSession::Present,
        Arc::clone(&second),
    ))])));
    let (terminal, handle) = HeadlessAttachTerminal::new(80, 24);
    let reconnect = scripted_reconnect(Arc::clone(&slots));
    let attach = switchy_async::task::spawn(async move {
        let mut terminal = terminal;
        run_session_attach_with_terminal_reconnecting(
            client,
            Some(&FAKE_SESSION.to_string()),
            None,
            false,
            None,
            &mut terminal,
            Some(BmuxConfig::default()),
            None,
            None,
            Some(reconnect),
        )
        .await
    });
    eventually("the first hydrate", || {
        first.served("attach-snapshot-state") > 0
    })
    .await;
    // The path dies silently: no reset, no EOF, every request times out.
    first.silent.store(true, Ordering::SeqCst);
    handle.send_event(Event::Resize(100, 30)).unwrap();
    eventually("the rehydrate on a new connection", || {
        second
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|server| server.served("attach-snapshot-state") > 0)
    })
    .await;
    assert!(!attach.is_finished(), "the attach loop keeps running");
    attach.abort();
}

// ── An embedder's own frontend ──────────────────────────────────────────

/// A headless terminal that hands its attachment an embedder's frontend.
struct EmbedderTerminal {
    inner: HeadlessAttachTerminal,
    frontend: Option<super::super::frontend_bindings::EmbedderFrontend>,
}

impl Write for EmbedderTerminal {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl AttachTerminal for EmbedderTerminal {
    fn geometry(&self) -> TerminalGeometry {
        self.inner.geometry()
    }

    fn enter_attach_mode(
        &mut self,
        kitty_keyboard_enabled: bool,
        mouse_capture_enabled: bool,
        outer_paste_capture_enabled: bool,
    ) -> Result<bool> {
        self.inner.enter_attach_mode(
            kitty_keyboard_enabled,
            mouse_capture_enabled,
            outer_paste_capture_enabled,
        )
    }

    fn next_event(&mut self) -> AttachTerminalEventFuture<'_> {
        self.inner.next_event()
    }

    fn take_embedder_frontend(
        &mut self,
    ) -> Option<super::super::frontend_bindings::EmbedderFrontend> {
        self.frontend.take()
    }

    fn restore_after_attach_ui(&mut self) -> Result<()> {
        self.inner.restore_after_attach_ui()
    }

    #[cfg(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    ))]
    fn detect_image_capabilities(&mut self) -> bmux_image::host_caps::HostImageCapabilities {
        self.inner.detect_image_capabilities()
    }

    fn detect_left_right_margins(&mut self) -> Option<bool> {
        self.inner.detect_left_right_margins()
    }
}

/// Held by each test that opens an embedder frontend: [`embedder_trees`] counts
/// the whole process's, and `cargo test` runs tests side by side in one process.
static EMBEDDER_FRONTENDS: std::sync::LazyLock<switchy_async::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| switchy_async::sync::Mutex::new(()));

/// Unfinished embedder-frontend scope trees in this process.
fn embedder_trees() -> usize {
    bmux_plugin_runtime::unfinished_instances()
        .iter()
        .filter(|holders| {
            holders.instance_label.as_deref()
                == Some(super::super::frontend_bindings::EMBEDDER_FRONTEND_LABEL)
        })
        .count()
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedder_frontends_serve_each_attachment_and_retire_with_it() {
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    for round in 0..2 {
        let (client, server) = FakeAttachServer::connect(FakeSession::Present).await;
        let ((prompts, _actions), frontend) =
            super::super::frontend_bindings::EmbedderFrontend::new().unwrap();
        assert_eq!(embedder_trees(), 1, "round {round}: the frontend's tree");
        let retirement = frontend.retirement();
        let (inner, handle) = HeadlessAttachTerminal::new(80, 24);
        let mut terminal = EmbedderTerminal {
            inner,
            frontend: Some(frontend),
        };
        let attach = switchy_async::task::spawn(async move {
            run_session_attach_with_terminal_reconnecting(
                client,
                Some(&FAKE_SESSION.to_string()),
                None,
                false,
                None,
                &mut terminal,
                Some(BmuxConfig::default()),
                None,
                None,
                None,
            )
            .await
        });
        // A prompt queued before the attachment serves it opens once it does.
        let title = format!("Embedder prompt {round}");
        let answer = prompts
            .submit(bmux_plugin::prompt::PromptRequest::confirm(title.clone()))
            .unwrap();
        eventually("the embedder's prompt", || screen(&handle).contains(&title)).await;

        server.kill.notify_one();
        let outcome = attach.await.unwrap().unwrap();
        assert_eq!(outcome.exit_reason, AttachExitReason::ConnectionLost);
        assert!(
            answer.await.is_err(),
            "an unanswered prompt fails once its attachment ends"
        );
        retirement.retire().await.unwrap();
        assert_eq!(embedder_trees(), 0, "round {round}: no tree remains");
    }
}

/// A plugin shows what it is doing, then withdraws that and asks. Nothing else
/// happens meanwhile, so only the prompts can make the attachment draw.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_withdrawn_prompt_leaves_an_idle_attachment_and_the_next_one_shows() {
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    let (client, server) = FakeAttachServer::connect(FakeSession::Present).await;
    let ((prompts, _actions), frontend) =
        super::super::frontend_bindings::EmbedderFrontend::new().unwrap();
    let retirement = frontend.retirement();
    let (inner, handle) = HeadlessAttachTerminal::new(80, 24);
    let mut terminal = EmbedderTerminal {
        inner,
        frontend: Some(frontend),
    };
    let attach = switchy_async::task::spawn(async move {
        run_session_attach_with_terminal_reconnecting(
            client,
            Some(&FAKE_SESSION.to_string()),
            None,
            false,
            None,
            &mut terminal,
            Some(BmuxConfig::default()),
            None,
            None,
            None,
        )
        .await
    });
    let prompt = |title: &str| {
        prompts
            .submit(bmux_plugin::prompt::PromptRequest::confirm(title))
            .unwrap()
    };
    let working = prompt("Working on it");
    eventually("the first prompt", || {
        screen(&handle).contains("Working on it")
    })
    .await;
    // This server does not push, so the attachment keeps asking it. Unanswered, it stops.
    server.silent.store(true, Ordering::SeqCst);
    eventually("a request without an answer", || {
        server.unanswered.load(Ordering::SeqCst) > 0
    })
    .await;

    let asked = switchy_time::instant_now();
    drop(working);
    let question = prompt("Go on?");
    eventually("the next prompt", || screen(&handle).contains("Go on?")).await;
    drop(question);
    eventually("no prompt", || !screen(&handle).contains("Go on?")).await;
    // Not by the request that gave up waiting for its answer.
    assert!(
        switchy_time::instant_now().saturating_duration_since(asked) < HANG_GUARD,
        "{:?}",
        switchy_time::instant_now().saturating_duration_since(asked)
    );

    server.kill.notify_one();
    attach.await.unwrap().unwrap();
    retirement.retire().await.unwrap();
}

// ── An attachment nothing wakes ─────────────────────────────────────────

/// Input that arrives just as a frame is due, after the pass has looked for some: one event for
/// each such frame, and the last two together. Counts what the attachment took and handled of it.
#[derive(Default)]
struct LateInput {
    waiting: VecDeque<Event>,
    arrived: VecDeque<Event>,
    /// How often this pass asked whether the terminal is behind: at its start, then for a frame.
    questions: usize,
    taken: usize,
    handled: usize,
    /// The attachment said it had handled everything while it had not.
    early: usize,
    /// It showed its session with an event set aside.
    set_aside: usize,
}

/// A terminal that stops taking output, until it catches up.
#[derive(Default)]
struct StuckTerminal {
    is_stuck: std::sync::atomic::AtomicBool,
    caught_up: Arc<switchy_async::sync::Notify>,
}

impl StuckTerminal {
    fn stop(&self) {
        self.is_stuck.store(true, Ordering::SeqCst);
    }

    fn catch_up(&self) {
        self.is_stuck.store(false, Ordering::SeqCst);
        self.caught_up.notify_one();
    }
}

/// An embedder's terminal that counts the attach loop's passes, and can be found behind once.
struct WatchedTerminal {
    embedder: EmbedderTerminal,
    passes: Arc<AtomicUsize>,
    /// The next question whether it is behind finds it so, and it has caught up right after.
    behind: Arc<switchy_thread::sync::atomic::AtomicBool>,
    stuck: Arc<StuckTerminal>,
    surfaces: Arc<switchy_thread::sync::OnceLock<Arc<bmux_plugin::surface::PluginSurfaceRegistry>>>,
    late: Arc<Mutex<LateInput>>,
}

impl Write for WatchedTerminal {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.embedder.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.embedder.flush()
    }
}

impl AttachTerminal for WatchedTerminal {
    fn geometry(&self) -> TerminalGeometry {
        self.embedder.geometry()
    }

    fn output_backlogged(&self) -> bool {
        let mut late = self.late.lock().unwrap();
        late.questions += 1;
        if late.questions == 2 {
            let count = if late.waiting.len() == 2 { 2 } else { 1 };
            for _ in 0..count {
                let event = late.waiting.pop_front();
                late.arrived.extend(event);
            }
        }
        drop(late);
        self.behind.swap(false, Ordering::SeqCst) || self.stuck.is_stuck.load(Ordering::SeqCst)
    }

    fn output_caught_up(&self) -> Option<Arc<switchy_async::sync::Notify>> {
        Some(Arc::clone(&self.stuck.caught_up))
    }

    fn take_owned_action(&mut self) -> Option<String> {
        let mut late = self.late.lock().unwrap();
        late.handled = (late.handled + 1).min(late.taken);
        None
    }

    fn set_attached_session_id(&self, _session_id: Uuid) {
        let mut late = self.late.lock().unwrap();
        late.early += usize::from(late.handled < late.taken);
    }

    fn show_attached_session_id(&self, _session_id: Uuid) {
        self.late.lock().unwrap().set_aside += 1;
    }

    fn enter_attach_mode(
        &mut self,
        kitty_keyboard_enabled: bool,
        mouse_capture_enabled: bool,
        outer_paste_capture_enabled: bool,
    ) -> Result<bool> {
        self.embedder.enter_attach_mode(
            kitty_keyboard_enabled,
            mouse_capture_enabled,
            outer_paste_capture_enabled,
        )
    }

    fn next_event(&mut self) -> AttachTerminalEventFuture<'_> {
        let mut late = self.late.lock().unwrap();
        if let Some(event) = late.arrived.pop_front() {
            late.taken += 1;
            return Box::pin(std::future::ready(Ok(Some(event))));
        }
        drop(late);
        self.embedder.next_event()
    }

    fn fence_private_input(&mut self) -> Result<u64> {
        Ok(1)
    }

    fn resume_private_input(&mut self, _generation: u64) -> Result<()> {
        Ok(())
    }

    fn take_embedder_frontend(
        &mut self,
    ) -> Option<super::super::frontend_bindings::EmbedderFrontend> {
        self.embedder.take_embedder_frontend()
    }

    // Called once in every pass.
    fn observe_scrollback(&self, active: bool) {
        self.passes.fetch_add(1, Ordering::SeqCst);
        self.late.lock().unwrap().questions = 0;
        self.embedder.inner.observe_scrollback(active);
    }

    fn observe_surfaces(&self, surfaces: &Arc<bmux_plugin::surface::PluginSurfaceRegistry>) {
        let _ = self.surfaces.set(Arc::clone(surfaces));
    }

    fn restore_after_attach_ui(&mut self) -> Result<()> {
        self.embedder.restore_after_attach_ui()
    }

    #[cfg(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    ))]
    fn detect_image_capabilities(&mut self) -> bmux_image::host_caps::HostImageCapabilities {
        self.embedder.detect_image_capabilities()
    }

    fn detect_left_right_margins(&mut self) -> Option<bool> {
        self.embedder.detect_left_right_margins()
    }
}

/// An attachment to a server that pushes, so nothing polls: once settled, only what a test
/// does wakes its loop. A test holds [`EMBEDDER_FRONTENDS`] while it has one.
struct QuietAttachment {
    server: FakeAttachServer,
    prompts: bmux_plugin::prompt::PromptPort,
    /// Dropped, it would end the frontend, and its prompts with it.
    actions: bmux_plugin::action_dispatch::ActionDispatchPort,
    handle: HeadlessAttachTerminalHandle,
    passes: Arc<AtomicUsize>,
    behind: Arc<switchy_thread::sync::atomic::AtomicBool>,
    stuck: Arc<StuckTerminal>,
    /// The surfaces plugins publish to the attachment.
    surfaces: Arc<switchy_thread::sync::OnceLock<Arc<bmux_plugin::surface::PluginSurfaceRegistry>>>,
    late: Arc<Mutex<LateInput>>,
    attach: switchy_async::task::JoinHandle<Result<AttachRunOutcome>>,
    retirement: super::super::frontend_bindings::EmbedderRetirement,
    revision: u64,
}

const SECOND_PANE: Uuid = Uuid::from_u128(0x9a4f);

/// A plugin publishes a panel, which embeds a pane's content when it says so.
fn publish_test_panel(
    registry: &bmux_plugin::surface::PluginSurfaceRegistry,
    revision: u64,
    embeds: bool,
) {
    use bmux_plugin::surface::{PluginSurfaceSnapshot, PluginSurfaceTarget};
    let mut panel = tests::embedding_panel("panel", SECOND_PANE);
    panel.revision = revision;
    panel.target = PluginSurfaceTarget::Explicit(ExtensionRect::new(60, 0, 20, 24));
    if !embeds {
        panel
            .items
            .retain(|item| !matches!(item.item, bmux_plugin::RenderLayerItem::Embed(_)));
    }
    let surfaces = vec![panel];
    registry
        .publish("test.panel", PluginSurfaceSnapshot { revision, surfaces })
        .unwrap();
}

/// Wait until the loop that counts `passes` sleeps.
async fn asleep(passes: &AtomicUsize) {
    let mut last = (usize::MAX, switchy_time::instant_now());
    eventually("a sleeping attach loop", || {
        let passes = passes.load(Ordering::SeqCst);
        if passes != last.0 {
            last = (passes, switchy_time::instant_now());
        }
        switchy_time::instant_now().saturating_duration_since(last.1) > Duration::from_millis(300)
    })
    .await;
}

/// How often the loop that counts `passes` runs in ten seconds in which nothing happens.
async fn idle_passes(passes: &AtomicUsize, showing: &str) -> usize {
    let before = passes.load(Ordering::SeqCst);
    switchy_async::time::sleep(Duration::from_secs(10)).await;
    let passes = passes.load(Ordering::SeqCst) - before;
    println!("idle for 10 s with {showing}: {passes} passes");
    passes
}

fn attach_state_reply<T: serde::Serialize>(value: T) -> FakeAnswer {
    use bmux_pane_runtime_plugin_api::attach_runtime_state::AttachStateError;
    FakeAnswer::Reply(
        bmux_plugin_sdk::encode_service_message(&Ok::<_, AttachStateError>(value)).unwrap(),
    )
}

/// Scroll up, and wait for the capture of the history that frozen scrollback takes.
async fn scroll_into_a_capture(server: &FakeAttachServer, handle: &HeadlessAttachTerminalHandle) {
    use bmux_pane_runtime_plugin_api::attach_runtime_state as state;
    server.answer(
        "attach-history-capture-v1",
        attach_state_reply(state::HistoryCaptureV1 {
            width: 78,
            height: 22,
            history_truncated: false,
            history_line_count: 200,
            capture_id: Uuid::from_u128(0xca97),
            pin: state::PaneScrollbackPin {
                pane_id: FAKE_PANE,
                pin_id: 1,
                total_scrolled_rows: 100,
                max_scrollback_offset: 100,
                stream_end: 0,
            },
        }),
    );
    for operation in [
        "read-capture-slices",
        "attach-history-slice-v1",
        "attach-main-row-slice-v1",
    ] {
        server.answer(operation, FakeAnswer::Silence);
    }
    handle
        .send_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 10,
            row: 10,
            modifiers: KeyModifiers::NONE,
        }))
        .unwrap();
    eventually("the frozen scrollback", || {
        server.served("attach-history-capture-v1") > 0 && handle.scrollback_active()
    })
    .await;
}

impl QuietAttachment {
    async fn start(config: BmuxConfig) -> Self {
        let (client, server) = FakeAttachServer::connect(FakeSession::Present).await;
        server.quiet();
        let ((prompts, actions), frontend) =
            super::super::frontend_bindings::EmbedderFrontend::new().unwrap();
        let retirement = frontend.retirement();
        let (inner, handle) = HeadlessAttachTerminal::new(80, 24);
        let passes = Arc::new(AtomicUsize::new(0));
        let behind = Arc::new(switchy_thread::sync::atomic::AtomicBool::new(false));
        let stuck = Arc::<StuckTerminal>::default();
        let surfaces = Arc::default();
        let late = Arc::<Mutex<LateInput>>::default();
        let mut terminal = WatchedTerminal {
            embedder: EmbedderTerminal {
                inner,
                frontend: Some(frontend),
            },
            passes: Arc::clone(&passes),
            behind: Arc::clone(&behind),
            stuck: Arc::clone(&stuck),
            surfaces: Arc::clone(&surfaces),
            late: Arc::clone(&late),
        };
        let attach = switchy_async::task::spawn(async move {
            run_session_attach_with_terminal_reconnecting(
                client,
                Some(&FAKE_SESSION.to_string()),
                None,
                false,
                None,
                &mut terminal,
                Some(config),
                None,
                None,
                None,
            )
            .await
        });
        eventually("pushed output", || server.served("subscribe") > 0).await;
        let attachment = Self {
            server,
            prompts,
            actions,
            handle,
            passes,
            behind,
            stuck,
            surfaces,
            late,
            attach,
            retirement,
            revision: 0,
        };
        attachment.settle().await;
        attachment
    }

    /// Wait until the loop sleeps.
    async fn settle(&self) {
        asleep(&self.passes).await;
    }

    fn shows(&self, text: &str) -> bool {
        screen(&self.handle).contains(text)
    }

    /// The server says the layout changed.
    async fn layout_changed(&mut self) {
        self.revision += 1;
        self.server
            .announce(pane_events::PaneEvent::AttachViewChanged {
                context_id: Some(FAKE_CONTEXT),
                session_id: FAKE_SESSION,
                revision: self.revision,
                components: vec![pane_events::AttachViewComponent::Layout],
            })
            .await;
    }

    /// A plugin publishes a panel, which embeds a pane's content when it says so.
    fn publish_panel(&self, revision: u64, embeds: bool) {
        publish_test_panel(self.surfaces.get().unwrap(), revision, embeds);
    }

    /// The pane was split.
    async fn split(&mut self) {
        self.server.has_two_panes();
        self.layout_changed().await;
    }

    async fn pane_exited(&self) {
        self.server
            .announce(pane_events::PaneEvent::Exited {
                session_id: FAKE_SESSION,
                pane_id: FAKE_PANE,
                reason: None,
            })
            .await;
    }

    /// Scroll up in the pane, whose scrollback is frozen; its history never comes.
    async fn freeze(&self) {
        super::super::scrollback_modes::set_runtime_mode(
            &attach_config_paths(),
            FAKE_SESSION,
            FAKE_PANE,
            bmux_config::ScrollbackMode::Frozen,
        )
        .unwrap();
        scroll_into_a_capture(&self.server, &self.handle).await;
    }

    /// How often the loop runs in ten seconds in which nothing happens.
    async fn idle_passes(&self, showing: &str) -> usize {
        idle_passes(&self.passes, showing).await
    }

    async fn end(self) {
        self.server.kill.notify_one();
        self.attach.await.unwrap().unwrap();
        self.retirement.retire().await.unwrap();
    }
}

impl QuietAttachment {
    fn types(&self, text: &str) {
        for letter in text.chars() {
            let key = match letter {
                '\r' => KeyCode::Enter,
                letter => KeyCode::Char(letter),
            };
            self.handle
                .send_event(Event::Key(KeyEvent::new(key, KeyModifiers::NONE)))
                .unwrap();
        }
    }

    /// How often something was typed into the pane.
    fn typed(&self) -> usize {
        self.server.served("pane-direct-input")
    }
}

fn asks_for(title: &str) -> bmux_plugin::prompt::PromptRequest {
    bmux_plugin::prompt::PromptRequest::text_input(title)
}

fn said(text: &str) -> bmux_plugin::prompt::PromptResponse {
    bmux_plugin::prompt::PromptResponse::Submitted(bmux_plugin::prompt::PromptValue::Text(
        text.to_string(),
    ))
}

/// Someone opens the finder and types at once: the prompt and the keys are all there when the
/// loop looks (it runs on this thread, which does not yield between them).
#[switchy_async::test]
async fn what_is_typed_before_a_prompt_shows_goes_to_it() {
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    let attachment = QuietAttachment::start(BmuxConfig::default()).await;
    let answer = attachment.prompts.submit(asks_for("Where to?")).unwrap();
    attachment.types("work\r");
    assert_eq!(answer.await.unwrap(), said("work"));
    assert_eq!(attachment.typed(), 0, "keys went to the pane");
    attachment.end().await;
}

/// Someone answers a prompt they see and types on at once, before a frame shows that it is gone.
#[switchy_async::test]
async fn what_is_typed_right_after_the_answer_to_a_prompt_that_shows_goes_to_the_pane() {
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    let attachment = QuietAttachment::start(BmuxConfig::default()).await;
    let answer = attachment.prompts.submit(asks_for("Where to?")).unwrap();
    eventually("the prompt", || attachment.shows("Where to?")).await;
    attachment.types("work\rx");
    assert_eq!(answer.await.unwrap(), said("work"));
    eventually("the key in the pane", || attachment.typed() > 0).await;
    attachment.end().await;
}

/// Whoever asked still acts on the answer, here by asking more: what is typed meanwhile is for
/// that, and what is typed once they are done is for the pane.
#[switchy_async::test]
async fn what_is_typed_after_an_answer_waits_until_it_was_acted_on() {
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    let attachment = QuietAttachment::start(BmuxConfig::default()).await;
    let (answer, acting) = attachment
        .prompts
        .submit_acting(asks_for("Where to?"))
        .unwrap();
    attachment.types("work\rnow\r");
    assert_eq!(answer.await.unwrap(), said("work"));
    attachment.settle().await;
    assert_eq!(attachment.typed(), 0, "keys went to the pane");
    // It may ask more while it acts.
    let answer = attachment.prompts.submit(asks_for("When?")).unwrap();
    assert_eq!(answer.await.unwrap(), said("now"));
    attachment.types("x");
    attachment.settle().await;
    assert_eq!(attachment.typed(), 0, "keys went to the pane");
    drop(acting);
    eventually("the key in the pane", || attachment.typed() > 0).await;
    attachment.end().await;
}

/// Whoever asked never acts on the answer: the keyboard works again.
#[switchy_async::test]
async fn an_answer_nobody_acts_on_holds_typing_only_so_long() {
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    let attachment = QuietAttachment::start(BmuxConfig::default()).await;
    let (answer, acting) = attachment
        .prompts
        .submit_acting(asks_for("Where to?"))
        .unwrap();
    attachment.types("work\rx");
    assert_eq!(answer.await.unwrap(), said("work"));
    eventually("the key in the pane", || attachment.typed() > 0).await;
    drop(acting);
    attachment.end().await;
}

fn unfreezing_after(seconds: u64) -> BmuxConfig {
    let mut config = BmuxConfig::default();
    config.behavior.scrollback.auto_unfreeze_after = seconds;
    config
}

/// The terminal catches up between the pass that puts the frame off and the next one, so its
/// notification has nobody to wake.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_frame_put_off_for_a_terminal_that_then_catches_up_is_drawn() {
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    let attachment = QuietAttachment::start(BmuxConfig::default()).await;
    attachment.behind.store(true, Ordering::SeqCst);
    let _question = attachment
        .prompts
        .submit(bmux_plugin::prompt::PromptRequest::confirm("Go on?"))
        .unwrap();
    eventually("the prompt", || attachment.shows("Go on?")).await;
    assert!(
        !attachment.behind.load(Ordering::SeqCst),
        "a frame was put off"
    );
    attachment.end().await;
}

/// A program copies again and again while the terminal takes nothing. Handing it every copy would
/// make the attachment wait for it, keys included, so the terminal gets the newest once it caught
/// up; and what is still held when the user detaches goes out then.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn copies_wait_for_the_terminal_and_the_last_goes_out_at_the_latest_with_a_detach() {
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    let mut config = BmuxConfig::default();
    config.clipboard.osc52 = bmux_config::ClipboardOsc52Policy::Allow;
    config.clipboard.copy_to_terminal = bmux_config::ClipboardCopyToTerminal::Always;
    let attachment = QuietAttachment::start(config).await;
    let handle = attachment.handle.clone();
    let sent = |text: &str| {
        let sequence = bmux_tui::clipboard::osc52_copy(text).unwrap();
        let output = handle.output_bytes();
        output.windows(sequence.len()).any(|part| part == sequence)
    };
    let applied = |count| {
        let server = &attachment.server;
        eventually("the output applied", move || {
            server.served("applied") >= count
        })
    };

    attachment.stuck.stop();
    for sequence in 1..=6 {
        attachment
            .server
            .output(sequence, &format!("copy {sequence}"))
            .await;
        applied(usize::try_from(sequence).unwrap()).await;
    }
    attachment.settle().await;
    assert!((1..=6).all(|copy| !sent(&format!("copy {copy}"))));
    attachment.stuck.catch_up();
    eventually("the newest copy", || sent("copy 6")).await;
    assert!((1..=5).all(|copy| !sent(&format!("copy {copy}"))));

    attachment.stuck.stop();
    attachment.server.output(7, "the last copy").await;
    applied(7).await;
    attachment.settle().await;
    assert!(!sent("the last copy"));
    let detached = Ok::<u8, attach_terminal_commands::AttachCommandError>(1);
    attachment.server.answer(
        "detach",
        FakeAnswer::Reply(bmux_plugin_sdk::encode_service_message(&detached).unwrap()),
    );
    attachment.actions.dispatch("detach").unwrap();
    let outcome = switchy_async::time::timeout(HANG_GUARD, attachment.attach)
        .await
        .expect("a detach")
        .unwrap()
        .unwrap();
    assert_eq!(outcome.exit_reason, AttachExitReason::Detached);
    assert!(sent("the last copy"));
    attachment.retirement.retire().await.unwrap();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_status_set_after_its_rows_were_published_is_shown() {
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    let mut attachment = QuietAttachment::start(BmuxConfig::default()).await;
    attachment
        .server
        .answer("attach-layout-state", FakeAnswer::Refuse);
    attachment.layout_changed().await;
    eventually("the refusal", || attachment.shows("layout refresh failed")).await;
    attachment.end().await;
}

/// The layout stays refused, so an event with nothing to draw sets the same status after the
/// rows were published.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_status_set_again_with_nothing_to_draw_still_expires() {
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    let mut attachment = QuietAttachment::start(BmuxConfig::default()).await;
    attachment
        .server
        .answer("attach-layout-state", FakeAnswer::Refuse);
    attachment.layout_changed().await;
    eventually("the refusal", || attachment.shows("layout refresh failed")).await;
    let refused = attachment.server.served("attach-layout-state");
    attachment
        .server
        .announce(pane_events::PaneEvent::ClientAttached {
            session_id: FAKE_SESSION,
        })
        .await;
    eventually("another refusal", || {
        attachment.server.served("attach-layout-state") > refused
    })
    .await;
    eventually("no status", || !attachment.shows("layout refresh failed")).await;
    attachment.end().await;
}

pub(super) fn history_window(width: usize, rows: usize, offset: usize) -> PaneScrollbackWindow {
    PaneScrollbackWindow {
        screen_rows: 0,
        images: Vec::new(),
        projection_width: width,
        row_places: Vec::new(),
        row_anchors: Vec::new(),
        palette: bmux_terminal_grid::StylePalette::default(),
        scrollback_offset: offset,
        max_scrollback_offset: 100,
        total_scrolled_rows: 100,
        rows: vec![bmux_terminal_grid::PhysicalRow::default(); rows],
    }
}

/// A finished history fetch can hold the rows of a position scrolled to meanwhile.
#[switchy_async::test]
async fn history_rows_that_are_already_here_are_drawn() {
    let (mut client, _) = scripted_client(Vec::new(), HANG_GUARD).await;
    let mut state = super::tests::attach_view_state_with_scrollback_fixture();
    let pane = state.focused_pane_id().unwrap();
    assert!(enter_attach_scrollback_for(&mut state, pane));
    let (width, rows) = attach_pane_inner_size(&state, pane).unwrap();
    let window = |offset| history_window(width, rows, offset);
    publish_scrollback_window(&mut state, pane, window(1));
    state.request_scroll_offset(pane, 2);
    state.scrollback_cache.insert(pane, None, &window(2));
    state.dirty.pane_dirty_ids.clear();

    ensure_pane_scrollback_windows(&mut client, &mut state, false).unwrap();

    let shown = state.pane_buffers[&pane].scrollback_window.as_ref();
    assert_eq!(shown.map(|window| window.scrollback_offset), Some(2));
    assert!(state.dirty.pane_dirty_ids.contains(&pane));
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn frozen_scrollback_expires_while_nothing_happens() {
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    let attachment = QuietAttachment::start(unfreezing_after(1)).await;
    let started = switchy_time::instant_now();
    attachment.freeze().await;
    eventually("live output", || {
        !attachment.handle.scrollback_active() && attachment.shows("frozen scrollback expired")
    })
    .await;
    // Not by the history request that gave up waiting for its answer.
    assert!(
        switchy_time::instant_now().saturating_duration_since(started) < HANG_GUARD,
        "{:?}",
        switchy_time::instant_now().saturating_duration_since(started)
    );
    // Its capture was freed once, and nothing was read from it afterwards.
    let served = attachment.server.operations.lock().unwrap().clone();
    let mut after = served
        .iter()
        .skip_while(|operation| *operation != "attach-pane-scrollback-unpin");
    assert!(after.next().is_some(), "not freed: {served:?}");
    assert!(
        !after.any(|operation| {
            [
                "attach-pane-scrollback-unpin",
                "read-capture-slices",
                "attach-history-slice-v1",
                "attach-main-row-slice-v1",
            ]
            .contains(&operation.as_str())
        }),
        "used after it was freed: {served:?}"
    );
    attachment.end().await;
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn keys_go_to_the_pane_again_once_its_frozen_scrollback_expired() {
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    let attachment = QuietAttachment::start(unfreezing_after(1)).await;
    attachment.freeze().await;
    eventually("live output", || !attachment.handle.scrollback_active()).await;
    attachment.settle().await;
    // In scrollback this goes to its top.
    attachment
        .handle
        .send_event(Event::Key(KeyEvent::new(
            KeyCode::Char('g'),
            KeyModifiers::NONE,
        )))
        .unwrap();
    eventually("the key at the pane", || {
        attachment.server.served("pane-direct-input") > 0
    })
    .await;
    attachment.end().await;
}

/// The default bindings: in scrollback the cursor keys move its cursor, and only there.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn cursor_keys_move_the_scrollback_cursor_and_reach_the_pane_only_outside_it() {
    let mut state = super::tests::attach_view_state_with_scrollback_fixture();
    let pane = state.focused_pane_id().unwrap();
    let refuse = || Reply::Error(bmux_ipc::ErrorCode::InvalidRequest, "refused");
    let (mut client, operations) =
        scripted_client((0..64).map(|_| refuse()).collect(), HANG_GUARD).await;
    let mut processor =
        InputProcessor::new(attach_keymap_from_config(&BmuxConfig::default()), false);
    let typed = || {
        let operations = operations.lock().unwrap();
        operations
            .iter()
            .filter(|name| *name == "pane-direct-input")
            .count()
    };
    assert!(enter_attach_scrollback(&mut state));
    // Its rows are here already, so nothing is fetched.
    let (width, rows) = attach_pane_inner_size(&state, pane).unwrap();
    publish_scrollback_window(&mut state, pane, history_window(width, rows, 0));
    processor.set_scroll_mode(state.scrollback_active());
    let cursor = |state: &AttachViewState| {
        let cursor = state.scrollback_for(pane)?.cursor;
        Some((cursor.row, cursor.col))
    };
    assert_eq!(cursor(&state), Some((3, 2)));
    let keys = [
        (KeyCode::Char('k'), (2, 2)),
        (KeyCode::Char('h'), (2, 1)),
        (KeyCode::Char('j'), (3, 1)),
        (KeyCode::Char('l'), (3, 2)),
        (KeyCode::Up, (2, 2)),
        (KeyCode::Left, (2, 1)),
        (KeyCode::Down, (3, 1)),
        (KeyCode::Right, (3, 2)),
    ];
    for (code, moved) in keys {
        press(&mut client, &mut processor, &mut state, code).await;
        assert_eq!(cursor(&state), Some(moved), "{code:?}");
    }
    assert_eq!(typed(), 0);

    state.exit_focused_scrollback();
    processor.set_scroll_mode(state.scrollback_active());
    for (sent, (code, _)) in keys.into_iter().enumerate() {
        press(&mut client, &mut processor, &mut state, code).await;
        eventually("the key at the pane", || typed() == sent + 1).await;
    }
}

/// `git push` typed after scrolling up must not end up in the shell, unseen.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn unbound_keys_and_pastes_reach_the_pane_only_outside_scroll_mode() {
    let mut state = super::tests::attach_view_state_with_scrollback_fixture();
    let pane = state.focused_pane_id().unwrap();
    let refuse = || Reply::Error(bmux_ipc::ErrorCode::InvalidRequest, "refused");
    let (mut client, operations) =
        scripted_client((0..64).map(|_| refuse()).collect(), HANG_GUARD).await;
    let mut processor =
        InputProcessor::new(attach_keymap_from_config(&BmuxConfig::default()), false);
    sync_attach_active_mode_from_processor(&mut state, processor.keymap(), None);
    let sent = || {
        let operations = operations.lock().unwrap();
        operations
            .iter()
            .filter(|name| *name == "pane-direct-input")
            .count()
    };
    let key = |character, modifiers| Event::Key(KeyEvent::new(KeyCode::Char(character), modifiers));
    let inputs = [
        key('x', KeyModifiers::NONE),
        key('d', KeyModifiers::CONTROL),
        key(';', KeyModifiers::NONE),
        Event::Paste("rm -rf build\n".into()),
    ];

    // Entered without the processor being told, as a plugin's action does.
    assert!(enter_attach_scrollback(&mut state));
    let (width, rows) = attach_pane_inner_size(&state, pane).unwrap();
    publish_scrollback_window(&mut state, pane, history_window(width, rows, 0));
    for input in &inputs {
        state.transient_status = None;
        take(&mut client, &mut processor, &mut state, input.clone()).await;
        let bound = matches!(input, Event::Key(key) if key.code == KeyCode::Char('d'));
        let hint = state.transient_status.clone().unwrap_or_default();
        assert_eq!(
            hint.starts_with("scroll mode: input not sent, "),
            !bound,
            "{input:?}: {hint}"
        );
    }
    native_committed_text(&mut client, &mut state, "ime", true)
        .await
        .unwrap();
    assert!(state.scrollback_active());
    // Input arrives in order, so anything sent above would be counted with the first below.
    state.exit_focused_scrollback();
    for (index, input) in inputs.into_iter().enumerate() {
        take(&mut client, &mut processor, &mut state, input).await;
        eventually("the input at the pane", || sent() > index).await;
        assert_eq!(sent(), index + 1, "something was sent from scroll mode");
    }
}

/// The wheel freezes a pane's scrollback under the same limit as the key.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_wheel_and_the_key_stop_at_the_frozen_pane_limit() {
    for (wheel, frozen_elsewhere) in [(true, false), (true, true), (false, false), (false, true)] {
        let mut state = super::tests::attach_view_state_with_scrollback_fixture();
        let mut config = BmuxConfig::default();
        config.behavior.scrollback = bmux_config::ScrollbackBehaviorConfig {
            mode: bmux_config::ScrollbackMode::Frozen,
            max_frozen_panes: 1,
            persist_pane_modes: false,
            ..bmux_config::ScrollbackBehaviorConfig::default()
        };
        state.config = super::super::live_config::fixed(config);
        let pane = state.focused_pane_id().unwrap();
        if frozen_elsewhere {
            let mut view = {
                assert!(enter_attach_scrollback(&mut state));
                let view = state.scrollback_for(pane).unwrap();
                state.exit_focused_scrollback();
                view
            };
            view.pin = Some(ScrollbackPin {
                capture: None,
                pin_id: 1,
                total_scrolled_rows: 0,
                max_scrollback_offset: 0,
                stream_end: 0,
                created_epoch_secs: 0,
            });
            state.pane_scrollback.insert(Uuid::from_u128(2), view);
        }
        let refuse = || Reply::Error(bmux_ipc::ErrorCode::InvalidRequest, "refused");
        let (mut client, operations) =
            scripted_client((0..16).map(|_| refuse()).collect(), HANG_GUARD).await;
        // Fetching the rows to show fails here; whether to freeze is decided before.
        let _ = if wheel {
            handle_attach_mouse_scrollback_with_window(
                &mut client,
                &mut state,
                Some(pane),
                MouseEventKind::ScrollUp,
            )
            .await
            .map(drop)
        } else {
            handle_attach_ui_action_with_scrollback(
                &mut client,
                &RuntimeAction::EnterScrollMode,
                &mut state,
                switchy_time::instant_now(),
            )
            .await
        };
        assert!(state.scrollback_active_for(pane), "live scrollback");
        let asked = operations
            .lock()
            .unwrap()
            .iter()
            .any(|name| name == "attach-history-capture-v1");
        assert_eq!(asked, !frozen_elsewhere, "wheel: {wheel}");
        assert_eq!(
            state.transient_status.as_deref()
                == Some("frozen scrollback pane limit reached; using live scrollback"),
            frozen_elsewhere,
            "wheel: {wheel}"
        );
    }
}

async fn press(
    client: &mut StreamingBmuxClient,
    processor: &mut InputProcessor,
    state: &mut AttachViewState,
    code: KeyCode,
) {
    let key = Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
    take(client, processor, state, key).await;
}

/// The attachment takes one event of its terminal.
pub(super) async fn take(
    client: &mut StreamingBmuxClient,
    processor: &mut InputProcessor,
    state: &mut AttachViewState,
    event: Event,
) {
    handle_attach_terminal_event(
        client,
        AttachTerminalEvent::from_terminal(
            event,
            switchy_time::instant_now(),
            TerminalGeometry { cols: 80, rows: 24 },
        ),
        processor,
        state,
        &mut DisplayCaptureFanout::default(),
        None,
    )
    .await
    .unwrap();
}

/// The server refuses to push a new pane's output: what one round of reads leaves of it is read
/// in the next.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn output_left_after_a_full_round_is_read() {
    use bmux_pane_runtime_plugin_api::attach_runtime_state::AttachPaneFrames;
    use bmux_pane_runtime_plugin_api::pane_runtime_pointer_grid_v3::GridCapabilities;
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    let mut attachment = QuietAttachment::start(BmuxConfig::default()).await;
    let capabilities = GridCapabilities {
        format_versions: vec![1],
    };
    let frames = |frames_still_pending| {
        attach_state_reply(AttachPaneFrames {
            frames: Vec::new(),
            frames_still_pending,
        })
    };
    let server = &attachment.server;
    server.answer(
        "capabilities",
        FakeAnswer::Reply(bmux_plugin_sdk::encode_service_message(&capabilities).unwrap()),
    );
    server.answer("frames", frames(false));
    server.answer("subscribe", FakeAnswer::Refuse);
    server.answer("attach-pane-frame-push", FakeAnswer::Refuse);
    attachment.split().await;
    eventually("a refused push", || {
        attachment.server.served("attach-pane-frame-push") > 0
    })
    .await;
    attachment.settle().await;

    attachment.server.answer("frames", frames(true));
    let before = attachment.server.served("frames");
    attachment
        .server
        .announce(pane_events::PaneEvent::OutputAvailable {
            session_id: FAKE_SESSION,
            pane_id: SECOND_PANE,
        })
        .await;
    eventually("more reads than one round makes", || {
        attachment.server.served("frames") - before > 2 * ATTACH_OUTPUT_DRAIN_MAX_ROUNDS
    })
    .await;
    attachment.server.answer("frames", frames(false));
    attachment.settle().await;
    attachment.end().await;
}

/// The frame of a changed layout is drawn before its new panes are pushed.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_pane_is_pushed_after_the_frame_that_shows_it() {
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    let mut attachment = QuietAttachment::start(BmuxConfig::default()).await;
    // Who sizes the session is asked meanwhile. The answer would wake the loop, but it may take
    // long, and an observer never asks.
    attachment
        .server
        .answer("current-viewport-owner", FakeAnswer::Silence);
    let before = attachment.server.served("subscribe");
    attachment.split().await;
    eventually("the new pane's subscription", || {
        attachment.server.served("subscribe") > before
    })
    .await;
    attachment.end().await;
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_attachment_sleeps() {
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    let attachment = QuietAttachment::start(BmuxConfig::default()).await;
    let passes = attachment.idle_passes("nothing on it").await;
    assert!(passes <= 2, "{passes}");
    attachment.end().await;
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_attachment_sleeps_under_a_prompt() {
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    let attachment = QuietAttachment::start(BmuxConfig::default()).await;
    let _question = attachment
        .prompts
        .submit(bmux_plugin::prompt::PromptRequest::confirm("Go on?"))
        .unwrap();
    eventually("the prompt", || attachment.shows("Go on?")).await;
    attachment.settle().await;
    let passes = attachment.idle_passes("a prompt").await;
    assert!(passes <= 2, "{passes}");
    attachment.end().await;
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_attachment_wakes_only_to_take_a_status_down() {
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    let attachment = QuietAttachment::start(BmuxConfig::default()).await;
    attachment.pane_exited().await;
    eventually("the status", || attachment.shows("exited")).await;
    let passes = attachment.idle_passes("a status that expires").await;
    assert!(!attachment.shows("exited"));
    assert!(passes <= 6, "{passes}");
    attachment.end().await;
}

/// Input found just before a frame is set aside for the next pass, and the frame drawn after it.
/// The terminal is not told that it was handled before it was: a playbook would type its next
/// keys into the tab the event was to leave.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_set_aside_is_not_reported_as_handled() {
    use super::super::state::MAX_PRE_RENDER_INPUT_PREEMPTIONS;
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    let key = || Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
    let moved = Event::Mouse(MouseEvent {
        kind: MouseEventKind::Moved,
        column: 3,
        row: 3,
        modifiers: KeyModifiers::NONE,
    });
    // So many keys that the frame then waits for no more, and a pointer move whose look for
    // further ones sets a key aside in just that pass.
    let mut many = vec![key(); usize::from(MAX_PRE_RENDER_INPUT_PREEMPTIONS) - 1];
    many.extend([moved, key()]);
    for (late, set_aside) in [(vec![key()], 1), (many, 10)] {
        let attachment = QuietAttachment::start(BmuxConfig::default()).await;
        let count = late.len();
        attachment.late.lock().unwrap().waiting = late.into();
        attachment.publish_panel(1, false);
        eventually("the panel", || attachment.shows("panel")).await;
        eventually("all input", || {
            attachment.late.lock().unwrap().handled == count
        })
        .await;
        attachment.settle().await;
        let (early, shown) = {
            let late = attachment.late.lock().unwrap();
            (late.early, late.set_aside)
        };
        assert_eq!(early, 0, "{count} events");
        assert_eq!(shown, set_aside, "{count} events");
        attachment.end().await;
    }
}

/// The status saying so goes away, and the layout is not asked for again by that.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_layout_does_not_keep_the_attachment_busy() {
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    let mut attachment = QuietAttachment::start(BmuxConfig::default()).await;
    let before = attachment.server.served("attach-layout-state");
    attachment
        .server
        .answer("attach-layout-state", FakeAnswer::Refuse);
    attachment.layout_changed().await;
    eventually("the refusal", || attachment.shows("layout refresh failed")).await;
    let passes = attachment
        .idle_passes("a layout the server refuses to send")
        .await;
    let asked = attachment.server.served("attach-layout-state") - before;
    println!("asked for the layout {asked} times");
    // The status and its expiry, as above. Windows took four passes once.
    assert!(passes <= 6, "{passes}");
    assert_eq!(asked, 1);
    assert!(!attachment.shows("layout refresh failed"));
    attachment.end().await;
}

/// A plugin's surface asks for a refused layout only when it changes what it embeds.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_layout_is_asked_for_again_for_new_embedded_content() {
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    let mut attachment = QuietAttachment::start(BmuxConfig::default()).await;
    attachment
        .server
        .answer("attach-layout-state", FakeAnswer::Refuse);
    attachment.layout_changed().await;
    eventually("the refusal", || attachment.shows("layout refresh failed")).await;
    eventually("no status", || !attachment.shows("layout refresh failed")).await;
    attachment.settle().await;
    attachment
        .server
        .answers
        .lock()
        .unwrap()
        .remove("attach-layout-state");

    let asked = || attachment.server.served("attach-layout-state");
    let refused = asked();
    attachment.publish_panel(1, false);
    eventually("the panel", || attachment.shows("panel")).await;
    attachment.settle().await;
    assert_eq!(asked(), refused, "the panel only draws");
    attachment.publish_panel(2, true);
    eventually("a request for the embed", || asked() > refused).await;
    attachment.end().await;
}

/// Whatever happens next asks again, and a layout that then comes is taken.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_layout_is_asked_for_again_when_something_happens() {
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    let mut attachment = QuietAttachment::start(BmuxConfig::default()).await;
    attachment
        .server
        .answer("attach-layout-state", FakeAnswer::Refuse);
    attachment.layout_changed().await;
    eventually("the refusal", || attachment.shows("layout refresh failed")).await;
    eventually("no status", || !attachment.shows("layout refresh failed")).await;
    attachment.settle().await;

    let asked = || attachment.server.served("attach-layout-state");
    let refused = asked();
    attachment
        .handle
        .send_event(Event::Key(KeyEvent::new(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
        )))
        .unwrap();
    eventually("a request after a key", || asked() > refused).await;
    eventually("the refusal", || attachment.shows("layout refresh failed")).await;
    eventually("no status", || !attachment.shows("layout refresh failed")).await;
    attachment.settle().await;

    let refused = asked();
    attachment
        .server
        .answers
        .lock()
        .unwrap()
        .remove("attach-layout-state");
    let unrelated = pane_events::PaneEvent::ClientAttached {
        session_id: FAKE_SESSION,
    };
    attachment.server.announce(unrelated.clone()).await;
    eventually("a request after an event", || asked() > refused).await;
    attachment.settle().await;
    let taken = asked();
    attachment.server.announce(unrelated).await;
    attachment.settle().await;
    assert_eq!(asked(), taken, "the layout came");
    attachment.end().await;
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_attachment_sleeps_over_frozen_scrollback() {
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    let attachment = QuietAttachment::start(unfreezing_after(3600)).await;
    attachment.freeze().await;
    attachment.settle().await;
    let passes = attachment.idle_passes("frozen scrollback").await;
    assert!(attachment.handle.scrollback_active());
    assert!(passes <= 2, "{passes}");
    attachment.end().await;
}

// ── Large input on its way to a pane ────────────────────────────────────

fn pane_takes_input() -> FakeAnswer {
    let taken = Ok::<_, pane_commands::PaneCommandError>(pane_commands::PaneAck {
        session_id: FAKE_SESSION,
        pane_id: FAKE_PANE,
    });
    FakeAnswer::Reply(bmux_plugin_sdk::encode_service_message(&taken).unwrap())
}

/// The answer to a part of large input: the pane took so many bytes of it.
fn pane_takes(count: u32) -> FakeAnswer {
    let taken = Ok::<_, pane_commands::PaneCommandError>(count);
    FakeAnswer::Reply(bmux_plugin_sdk::encode_service_message(&taken).unwrap())
}

fn pane_refuses_input() -> FakeAnswer {
    let refused = Err::<u32, _>(pane_commands::PaneCommandError::Failed {
        reason: "the terminal is closed".to_owned(),
    });
    FakeAnswer::Reply(bmux_plugin_sdk::encode_service_message(&refused).unwrap())
}

/// A bracketed paste whose bytes tell their place.
fn long_paste(length: usize) -> Vec<u8> {
    let text = (0..length)
        .map(|index| char::from(b'a' + u8::try_from((index / 7 + index / 1009) % 26).unwrap()))
        .collect::<String>();
    encode_bracketed_paste(&text, true)
}

async fn transfer_client() -> (
    StreamingBmuxClient,
    FakeAttachServer,
    super::super::pane_transfers::PaneTransfers,
) {
    let (client, server) = FakeAttachServer::connect(FakeSession::Present).await;
    (
        StreamingBmuxClient::from_client(client).unwrap(),
        server,
        super::super::pane_transfers::PaneTransfers::default(),
    )
}

/// To a server that takes input in part and to one that only takes whole messages.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_paste_arrives_whole_and_before_later_keys() {
    for operation in ["write-some", "pane-direct-input"] {
        let (mut client, server, mut transfers) = transfer_client().await;
        let partial = operation == "write-some";
        if partial {
            server.answer("write-some", pane_takes(u32::MAX));
        }
        server.answer("pane-direct-input", pane_takes_input());
        let mut expected = long_paste(200 * 1024);
        let parts = expected.len().div_ceil(super::super::pane_transfers::PART);
        for bytes in [expected.clone(), b"l".to_vec(), b"s".to_vec()] {
            transfers
                .send(&mut client, FAKE_SESSION, FAKE_PANE, bytes)
                .await
                .unwrap()
                .unwrap();
        }
        expected.extend(b"ls");
        if !partial {
            let absent = transfers.answered().await;
            assert_eq!(transfers.proceed(&mut client, absent).await, None);
        }
        // One part at a time, and the keys behind them together.
        for sent in 1..=parts + 1 {
            eventually("a part", || server.served(operation) == sent).await;
            let answer = transfers.answered().await;
            assert_eq!(server.served(operation), sent);
            assert_eq!(transfers.proceed(&mut client, answer).await, None);
        }
        let inputs = server.inputs();
        assert!(
            inputs
                .iter()
                .all(|(_, bytes)| bytes.len() <= super::super::pane_transfers::PART)
        );
        let arrived: Vec<u8> = inputs.into_iter().flat_map(|(_, bytes)| bytes).collect();
        assert!(arrived == expected, "every byte once and in order");
        // Nothing is left: a key goes straight to the pane again.
        transfers
            .send(&mut client, FAKE_SESSION, FAKE_PANE, b"x".to_vec())
            .await
            .unwrap()
            .unwrap();
        eventually("the next key", || {
            server.inputs().last() == Some(&(FAKE_PANE, b"x".to_vec()))
        })
        .await;
    }
}

/// A program that pauses, in the middle of a part too, gets the rest once it reads again.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_paste_waits_while_its_program_does_not_read() {
    let (mut client, server, mut transfers) = transfer_client().await;
    // What the pane takes of each message; all of any further one.
    let takes = [3000, 0, 0, 0, 0, 0, 1];
    let mut expected = long_paste(20 * 1024);
    server.answer("write-some", pane_takes(takes[0]));
    for bytes in [expected.clone(), b"ls".to_vec()] {
        transfers
            .send(&mut client, FAKE_SESSION, FAKE_PANE, bytes)
            .await
            .unwrap()
            .unwrap();
    }
    expected.extend(b"ls");
    let mut arrived = Vec::new();
    let mut notices = Vec::new();
    let mut answered = 0;
    while arrived.len() < expected.len() {
        let answer = switchy_async::time::timeout(Duration::from_secs(60), transfers.answered())
            .await
            .expect("an answer or the end of a pause");
        let inputs = server.inputs();
        if inputs.len() > answered {
            let (_, bytes) = &inputs[answered];
            let taken = takes
                .get(answered)
                .map_or(bytes.len(), |count| *count as usize);
            arrived.extend_from_slice(&bytes[..taken]);
            answered += 1;
            let next = takes.get(answered).copied().unwrap_or(u32::MAX);
            server.answer("write-some", pane_takes(next));
        }
        notices.extend(transfers.proceed(&mut client, answer).await);
    }
    assert!(arrived == expected, "every byte once and in order");
    assert_eq!(
        notices,
        ["The pane is not reading: the rest of the input waits"]
    );
}

/// A server that only takes whole messages cannot say that a program pauses, but delivers all
/// of a message to one that does: input that fits one message is sent as one.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_paste_that_fits_one_message_is_one_message_to_an_older_server() {
    let (mut client, server, mut transfers) = transfer_client().await;
    let (first, second) = (long_paste(30 * 1024), long_paste(40 * 1024));
    for bytes in [first.clone(), b"l".to_vec()] {
        transfers
            .send(&mut client, FAKE_SESSION, FAKE_PANE, bytes)
            .await
            .unwrap()
            .unwrap();
    }
    let absent = transfers.answered().await;
    assert_eq!(transfers.proceed(&mut client, absent).await, None);
    // It is known now.
    transfers
        .send(&mut client, FAKE_SESSION, FAKE_PANE, second.clone())
        .await
        .unwrap()
        .unwrap();
    eventually("both pastes", || server.inputs().len() == 2).await;
    let first = [first, b"l".to_vec()].concat();
    assert_eq!(server.inputs(), [(FAKE_PANE, first), (FAKE_PANE, second)]);
    assert_eq!(server.served("write-some"), 1);
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pane_that_does_not_read_a_paste_holds_up_no_other_pane() {
    let (mut client, server, mut transfers) = transfer_client().await;
    server.answer("write-some", FakeAnswer::Silence);
    for (pane, bytes) in [
        (FAKE_PANE, long_paste(20 * 1024)),
        (FAKE_PANE, b"y".to_vec()),
        (SECOND_PANE, b"z".to_vec()),
    ] {
        transfers
            .send(&mut client, FAKE_SESSION, pane, bytes)
            .await
            .unwrap()
            .unwrap();
    }
    eventually("the other pane's key", || {
        server.inputs().contains(&(SECOND_PANE, b"z".to_vec()))
    })
    .await;
    assert_eq!(
        server.inputs().len(),
        2,
        "the paste's first part and that key"
    );
    assert_eq!(
        transfers.connection_lost().as_deref(),
        Some("Paste stopped: the connection was lost; what was typed after it was not sent")
    );
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_paste_is_told_and_leaves_no_half_typed_line() {
    let (mut client, server, mut transfers) = transfer_client().await;
    server.answer("write-some", pane_takes(u32::MAX));
    let paste = long_paste(20 * 1024);
    for bytes in [paste.clone(), b"rm x\r".to_vec()] {
        transfers
            .send(&mut client, FAKE_SESSION, FAKE_PANE, bytes)
            .await
            .unwrap()
            .unwrap();
    }
    let first = transfers.answered().await;
    server.answer("write-some", pane_refuses_input());
    assert_eq!(transfers.proceed(&mut client, first).await, None);
    let second = transfers.answered().await;
    server.answer("write-some", pane_takes(u32::MAX));
    assert_eq!(
        transfers.proceed(&mut client, second).await.as_deref(),
        Some(
            "Paste stopped: the terminal is closed; \
             what was typed after it was not sent"
        )
    );
    // The program was sent the start of the paste, so it gets its end, and nothing else.
    let end = transfers.answered().await;
    assert_eq!(transfers.proceed(&mut client, end).await, None);
    let part = super::super::pane_transfers::PART;
    let inputs: Vec<Vec<u8>> = server
        .inputs()
        .into_iter()
        .map(|(_, bytes)| bytes)
        .collect();
    assert_eq!(
        inputs,
        [
            paste[..part].to_vec(),
            paste[part..2 * part].to_vec(),
            b"\x1b[201~".to_vec()
        ]
    );
}

// ── A native host's whole attachment ────────────────────────────────────

struct NativeAttachment {
    server: FakeAttachServer,
    handle: NativeAttachHandle,
    /// The servers its reconnects reach; none is left at first.
    slots: ServerSlots,
    frames: Arc<Mutex<Vec<(u64, String)>>>,
    watch: Arc<NativeAttachWatch>,
    attach: switchy_async::task::JoinHandle<Result<AttachRunOutcome>>,
}

impl NativeAttachment {
    /// Takes what panes copy, which [`Self::output`] does each time. A refused copy shows a
    /// message, and taking that down later wakes an attachment that is otherwise idle.
    async fn with_clipboard() -> Self {
        Self::start(|_| Ok(None)).await
    }

    async fn start(
        clipboard: impl FnMut(NativeClipboardRequest) -> Result<Option<String>> + Send + 'static,
    ) -> Self {
        let (client, server) = FakeAttachServer::connect(FakeSession::Present).await;
        server.answer("pane-direct-input", pane_takes_input());
        server.answer("write-some", pane_takes(u32::MAX));
        server.quiet();
        let frames = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&frames);
        let (handle, mut host) = NativeAttachHost::channel(80, 24, 1, move |delivery| {
            let buffer = delivery.prepared.buffer();
            let text = (0..24)
                .filter_map(|row| buffer.row_symbols(row))
                .collect::<Vec<_>>()
                .join("\n");
            seen.lock()
                .unwrap()
                .push((delivery.identity.viewport_generation, text));
            Ok(())
        })
        .unwrap();
        host.set_clipboard(clipboard);
        let watch = Arc::clone(&host.watch);
        let slots: ServerSlots = Arc::default();
        let next = Arc::clone(&slots);
        host.set_reconnect(move || {
            let slot = next.lock().unwrap().pop_front().flatten();
            async move {
                let Some((session, server)) = slot else {
                    bmux_error::bail!("connection refused");
                };
                let (client, fake) = FakeAttachServer::connect(session).await;
                fake.quiet();
                *server.lock().unwrap() = Some(fake);
                Ok(client)
            }
        });
        let mut config = BmuxConfig::default();
        config.clipboard.osc52 = bmux_config::ClipboardOsc52Policy::Allow;
        let attach = switchy_async::task::spawn(async move {
            run_native_with_client(client, &FAKE_SESSION.to_string(), config, host).await
        });
        eventually("the first frame", || {
            server.served("attach-snapshot-state") > 0 && !frames.lock().unwrap().is_empty()
        })
        .await;
        Self {
            server,
            handle,
            slots,
            frames,
            watch,
            attach,
        }
    }

    fn drawn(&self) -> usize {
        self.frames.lock().unwrap().len()
    }

    async fn settle(&self) {
        asleep(&self.watch.passes).await;
    }

    /// Cover the window, and wait until the attachment took that and what it had left to draw.
    async fn hide(&self) {
        let told = self.server.served("set-view-visible");
        self.send(NativeAttachEvent::Visibility {
            visible: false,
            guessed: false,
        });
        eventually("the hidden view reported", || {
            self.server.served("set-view-visible") > told
        })
        .await;
        self.settle().await;
    }

    /// See [`FakeAttachServer::output`].
    async fn output(&self, sequence: u64, text: &str) {
        self.server.output(sequence, text).await;
    }

    fn send(&self, event: NativeAttachEvent) {
        self.handle.try_send(event).unwrap();
    }

    fn key(&self, character: &str) {
        use bmux_frontend_runtime::input::{
            InputEvent, KeyEvent, KeyLocation, KeyPhase, LogicalKey, Modifiers, PhysicalKey,
        };
        self.send(NativeAttachEvent::Input(InputEvent::Key(KeyEvent {
            physical: PhysicalKey::Unidentified,
            location: KeyLocation::Standard,
            unmodified: None,
            logical: LogicalKey::Character(character.into()),
            phase: KeyPhase::Press,
            modifiers: Modifiers::default(),
            text: Some(character.into()),
        })));
    }

    fn resize(&self, columns: u16, rows: u16, viewport_generation: u64) {
        self.send(NativeAttachEvent::Resize {
            columns,
            rows,
            viewport_generation,
        });
    }

    /// The last frame, and the viewport it was drawn for.
    fn shows(&self) -> (u64, String) {
        self.frames.lock().unwrap().last().cloned().unwrap()
    }

    /// Lose the connection, with nothing to reconnect to yet.
    async fn lose_connection(&self) {
        self.server.kill.notify_one();
        eventually("the banner", || self.shows().1.contains("connection lost")).await;
    }

    /// Let the next attempt succeed, and wait until the view is rebuilt from the new server.
    async fn reconnect(&self) -> FakeAttachServer {
        let server = Arc::new(Mutex::new(None::<FakeAttachServer>));
        self.slots
            .lock()
            .unwrap()
            .push_back(Some((FakeSession::Present, Arc::clone(&server))));
        eventually("the rehydrate on the new connection", || {
            server
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|server| server.served("attach-snapshot-state") > 0)
        })
        .await;
        eventually("the banner taken down", || {
            !self.shows().1.contains("connection lost")
        })
        .await;
        server.lock().unwrap().take().unwrap()
    }

    /// The host closes the view.
    async fn end(self) {
        self.send(NativeAttachEvent::Close);
        switchy_async::time::timeout(HANG_GUARD, self.attach)
            .await
            .expect("closing the view ends the attachment")
            .unwrap()
            .unwrap();
    }
}

fn no_clipboard(_: NativeClipboardRequest) -> Result<Option<String>> {
    bmux_error::bail!("no clipboard")
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_resized_while_reconnecting_shows_the_banner_and_then_the_view_at_its_size() {
    let attachment = NativeAttachment::start(no_clipboard).await;
    attachment.lose_connection().await;
    attachment.resize(100, 30, 2);
    eventually("the banner at the new size", || {
        let (generation, text) = attachment.shows();
        generation == 2 && text.contains("connection lost")
    })
    .await;
    let server = attachment.reconnect().await;
    eventually("the new size at the server", || {
        server
            .asked::<attach_terminal_commands::client::AttachSetViewportRequest>(
                "attach-set-viewport",
            )
            .last()
            .is_some_and(|request| (request.cols, request.rows) == (100, 30))
    })
    .await;
    assert_eq!(attachment.shows().0, 2);
    attachment.end().await;
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn focus_and_visibility_that_changed_while_reconnecting_reach_the_new_connection() {
    use bmux_clients_plugin_api::clients_presence_commands_v1::client::SetTerminalFocusRequest;
    use bmux_clients_plugin_api::clients_view_visibility_v1::client::SetViewVisibleRequest;
    use bmux_frontend_runtime::input::InputEvent;
    let attachment = NativeAttachment::start(no_clipboard).await;
    attachment.send(NativeAttachEvent::Visibility {
        visible: false,
        guessed: false,
    });
    eventually("the hidden view reported", || {
        attachment.server.served("set-view-visible") > 0
    })
    .await;
    attachment.lose_connection().await;
    attachment.send(NativeAttachEvent::Visibility {
        visible: true,
        guessed: false,
    });
    attachment.send(NativeAttachEvent::Input(InputEvent::Focus(false)));
    // Taken by the time a frame of the size sent after them shows.
    attachment.resize(100, 30, 2);
    eventually("the banner at the new size", || attachment.shows().0 == 2).await;
    let server = attachment.reconnect().await;
    let focus: Vec<bool> = server
        .asked::<SetTerminalFocusRequest>("set-terminal-focus")
        .into_iter()
        .map(|request| request.focused)
        .collect();
    assert_eq!(focus, [false], "the window lost the keyboard");
    // It is seen all the same, which a server only takes from a view that says so.
    let visible: Vec<bool> = server
        .asked::<SetViewVisibleRequest>("set-view-visible")
        .into_iter()
        .map(|request| request.visible)
        .collect();
    assert_eq!(visible, [true], "the view shows");
    attachment.end().await;
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_clipboard_paste_reaches_the_pane_whole() {
    let text = "bmux ".repeat(40 * 1024);
    let pasted = text.clone();
    let attachment = NativeAttachment::start(move |_| Ok(Some(pasted.clone()))).await;
    attachment.send(NativeAttachEvent::PasteFromClipboard);
    attachment.key("x");
    let expected = format!("{text}x").into_bytes();
    let arrived = || -> Vec<u8> {
        let inputs = attachment.server.inputs();
        inputs.into_iter().flat_map(|(_, bytes)| bytes).collect()
    };
    eventually("the paste and the key", || {
        arrived().len() >= expected.len()
    })
    .await;
    assert!(arrived() == expected, "every byte once and in order");
    assert!(
        attachment
            .server
            .inputs()
            .iter()
            .all(|(_, bytes)| bytes.len() <= super::super::pane_transfers::PART)
    );
    attachment.end().await;
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_paste_is_shown() {
    let attachment = NativeAttachment::start(move |_| Ok(Some("bmux ".repeat(40 * 1024)))).await;
    attachment.server.answer("write-some", pane_refuses_input());
    attachment.send(NativeAttachEvent::PasteFromClipboard);
    eventually("the refusal", || {
        attachment.shows().1.contains("Paste stopped")
    })
    .await;
    attachment.end().await;
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clipboard_that_takes_its_time_holds_up_only_what_follows_the_paste() {
    let (answer, answers) = switchy_thread::sync::mpsc::channel::<String>();
    let attachment =
        NativeAttachment::start(move |_| Ok(Some(answers.recv_timeout(HANG_GUARD).unwrap()))).await;
    attachment.key("a");
    attachment.send(NativeAttachEvent::PasteFromClipboard);
    attachment.key("b");
    // The attachment goes on: it takes the window's new size and draws it.
    attachment.resize(100, 30, 2);
    eventually("a frame of the new size", || attachment.shows().0 == 2).await;
    let arrived = || -> Vec<u8> {
        let inputs = attachment.server.inputs();
        inputs.into_iter().flat_map(|(_, bytes)| bytes).collect()
    };
    assert_eq!(arrived(), b"a", "the key after the paste waits for it");
    answer.send("pasted".to_owned()).unwrap();
    eventually("the paste and the key", || arrived().len() >= 8).await;
    assert_eq!(arrived(), b"apastedb");
    attachment.end().await;
}

/// The wheel scrolls a pager: cursor keys go to the program on the alternate screen, as it reads
/// them, until it takes the mouse or turns mode 1007 off. Nothing goes to a program whose
/// scrollback shows, or that takes the mouse while the pointer is over the pane's border.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_wheel_sends_cursor_keys_to_a_program_on_the_alternate_screen() {
    let (client, server) = FakeAttachServer::connect(FakeSession::Present).await;
    let mut client = StreamingBmuxClient::from_client(client).unwrap();
    let mut view = super::tests::attach_view_state_with_scrollback_fixture();
    let pane = view.focused_pane_id().unwrap();
    let wheel_at = |kind, cell| MouseEvent {
        kind,
        column: cell,
        row: cell,
        modifiers: KeyModifiers::NONE,
    };
    let mut expected = Vec::new();
    for (output, wheel, sent) in [
        ("\x1b[?1049h", MouseEventKind::ScrollDown, "\x1b[B"),
        ("\x1b[?1h", MouseEventKind::ScrollUp, "\x1bOA"),
        ("\x1b[?1007l", MouseEventKind::ScrollUp, ""),
        ("\x1b[?1007h", MouseEventKind::ScrollLeft, ""),
        ("", MouseEventKind::ScrollUp, "\x1bOA"),
        (
            "\x1b[?1000h\x1b[?1006h",
            MouseEventKind::ScrollUp,
            "\x1b[<64;2;2M",
        ),
        ("border", MouseEventKind::ScrollDown, ""),
        ("scrollback", MouseEventKind::ScrollUp, ""),
        ("", MouseEventKind::ScrollDown, "\x1b[<65;2;2M"),
        ("\x1b[?1000l", MouseEventKind::ScrollDown, "\x1bOB"),
        ("scrollback", MouseEventKind::ScrollUp, ""),
        ("border", MouseEventKind::ScrollUp, "\x1bOA"),
    ] {
        let cell = if output == "border" { 0 } else { 2 };
        let scrolling = output == "scrollback";
        view.pane_scrollback.clear();
        if scrolling {
            assert!(enter_attach_scrollback(&mut view));
        } else if output != "border" {
            let buffer = view.pane_buffers.get_mut(&pane).unwrap();
            buffer.protocol_tracker.process(output.as_bytes());
        }
        let event = wheel_at(wheel, cell);
        let handled =
            handle_attach_mouse_wheel_auto(&mut client, &mut view, event, Some(pane), true).await;
        // The scrollback was asked of the server, and this one has none.
        assert_eq!(handled.is_err(), scrolling, "{output:?} {wheel:?}");
        match sent {
            "" => {}
            mouse if mouse.ends_with('M') => expected.push((pane, mouse.as_bytes().to_vec())),
            key => expected.push((pane, key.repeat(3).into_bytes())),
        }
        eventually("the input", || server.inputs().len() >= expected.len()).await;
        assert_eq!(server.inputs(), expected, "{output:?} {wheel:?}");
    }

    // Every setting scrolls the scrollback while it shows, also of a program that takes the mouse.
    for (output, setting) in [
        ("", bmux_config::AlternateScreenWheelBehavior::Ignore),
        ("", bmux_config::AlternateScreenWheelBehavior::ForwardOnly),
        (
            "\x1b[?1000h",
            bmux_config::AlternateScreenWheelBehavior::Ignore,
        ),
        ("", bmux_config::AlternateScreenWheelBehavior::ForwardOnly),
    ] {
        view.mouse.config.alternate_screen_wheel = setting;
        view.pane_scrollback.clear();
        let buffer = view.pane_buffers.get_mut(&pane).unwrap();
        buffer.protocol_tracker.process(output.as_bytes());
        assert!(enter_attach_scrollback(&mut view));
        let event = wheel_at(MouseEventKind::ScrollUp, 2);
        let handled =
            handle_attach_mouse_wheel_auto(&mut client, &mut view, event, Some(pane), true).await;
        assert!(handled.is_err(), "{setting:?} asked for no scrollback");
    }
    // A step the program is told of, behind anything sent before it.
    view.pane_scrollback.clear();
    let event = wheel_at(MouseEventKind::ScrollUp, 2);
    handle_attach_mouse_wheel_auto(&mut client, &mut view, event, Some(pane), true)
        .await
        .unwrap();
    expected.push((pane, b"\x1b[<64;2;2M".to_vec()));
    eventually("the last step", || server.inputs().len() >= expected.len()).await;
    assert_eq!(server.inputs(), expected);

    // A selection on the pager's live screen is closed by a step that the pager gets, and by no
    // other: not where a setting or a gesture takes it, nor over a pane without the focus.
    let buffer = view.pane_buffers.get_mut(&pane).unwrap();
    buffer.protocol_tracker.process(b"\x1b[?1000l");
    let focused = view.mouse.last_focused_pane_id;
    let elsewhere = Some(Uuid::from_u128(2));
    let keys = bmux_config::AlternateScreenWheelBehavior::CursorKeys;
    let ignore = bmux_config::AlternateScreenWheelBehavior::Ignore;
    for (setting, gesture, focus, closes) in [
        (ignore, None, focused, false),
        (keys, None, elsewhere, false),
        (keys, Some("scroll_down_line"), focused, false),
        (keys, Some("no such action"), focused, true),
        (keys, None, focused, true),
    ] {
        view.mouse.config.alternate_screen_wheel = setting;
        view.mouse.config.gesture_actions = gesture
            .map(|action| ("scroll_down".to_owned(), action.to_owned()))
            .into_iter()
            .collect();
        view.mouse.last_focused_pane_id = focus;
        view.pane_scrollback.clear();
        assert!(open_scrollback_by_mouse(&mut view, pane));
        assert!(begin_attach_selection(&mut view));
        let event = wheel_at(MouseEventKind::ScrollDown, 2);
        let now = switchy_time::instant_now();
        let geometry = TerminalGeometry { cols: 80, rows: 24 };
        // Scrolling the scrollback asks the server for it, and this one has none.
        let _ =
            handle_attach_mouse_event_at(&mut client, event, &mut view, None, now, geometry).await;
        assert_eq!(
            view.scrollback_active_for(pane),
            !closes,
            "{setting:?} {gesture:?} {focus:?}"
        );
        if closes {
            expected.push((pane, b"\x1bOB".repeat(3)));
        }
    }
    eventually("the pager's step", || {
        server.inputs().len() >= expected.len()
    })
    .await;
    assert_eq!(server.inputs(), expected);
}

/// A program told that a button is down hears that it is up before the view leaves it.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_view_that_switches_away_releases_the_button_a_pane_holds() {
    let (client, server) = FakeAttachServer::connect(FakeSession::Present).await;
    let mut client = StreamingBmuxClient::from_client(client).unwrap();
    let mut view = super::tests::attach_view_state_with_scrollback_fixture();
    let (session, pane) = (view.attached_id, view.focused_pane_id().unwrap());
    view.pane_mouse_protocol_hints.insert(
        pane,
        bmux_attach_layout_protocol::AttachMouseProtocolState {
            mode: bmux_attach_layout_protocol::AttachMouseProtocolMode::ButtonMotion,
            encoding: bmux_attach_layout_protocol::AttachMouseProtocolEncoding::Sgr,
        },
    );
    view.mouse
        .pane_presses
        .push(super::super::state::PanePress {
            button: MouseButton::Left,
            session,
            pane,
            cell: (2, 3),
        });
    // A paste is under way there, too: its program hears its end first.
    server.answer("write-some", pane_takes(10));
    view.pane_transfers
        .send(&mut client, session, pane, long_paste(20 * 1024))
        .await
        .unwrap()
        .unwrap();
    // How the switch itself goes does not matter here.
    let _ = retarget_attach_to_context(&mut client, &mut view, FAKE_CONTEXT).await;
    eventually("the release", || server.served("pane-direct-input") > 0).await;
    assert_eq!(
        server.operations.lock().unwrap()[..3],
        ["write-some", "write-some", "pane-direct-input"]
    );
    assert_eq!(
        server.inputs()[1..],
        [
            (pane, b"\x1b[201~".to_vec()),
            (pane, b"\x1b[<0;3;4m".to_vec())
        ]
    );
    assert!(view.mouse.pane_presses.is_empty());
    assert!(
        view.transient_status
            .as_deref()
            .is_some_and(|status| status.contains("Paste stopped"))
    );
}

/// Closing the view in the middle of a paste ends it for the program: what the next attachment
/// types is no part of it.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_view_that_closes_ends_the_paste_under_way() {
    let attachment = NativeAttachment::start(move |_| Ok(Some("bmux ".repeat(40 * 1024)))).await;
    attachment.output(1, "\x1b[?2004hready").await;
    eventually("the program", || attachment.shows().1.contains("ready")).await;
    // So little of each message that the paste does not end before the view does.
    attachment.server.answer("write-some", pane_takes(10));
    attachment.send(NativeAttachEvent::PasteFromClipboard);
    eventually("the paste under way", || {
        attachment.server.served("write-some") > 2
    })
    .await;
    let (operations, payloads) = (
        Arc::clone(&attachment.server.operations),
        Arc::clone(&attachment.server.payloads),
    );
    attachment.end().await;
    let operations = operations.lock().unwrap().clone();
    let last = operations
        .iter()
        .rposition(|operation| operation == "write-some")
        .unwrap();
    let request: bmux_pane_runtime_plugin_api::pane_runtime_partial_input_v1::client::WriteSomeRequest =
        bmux_plugin_sdk::decode_service_message(&payloads.lock().unwrap()[last]).unwrap();
    assert_eq!(request.data, b"\x1b[201~");
}

// ── A view nobody can see ───────────────────────────────────────────────

/// While the window is covered, output goes on being applied and acknowledged and what it sets
/// the clipboard to is copied, but nothing is drawn: not for output, a plugin's surface or a
/// changed layout. Shown again, the view is drawn once, as it is now.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hidden_view_draws_nothing_until_it_shows_again() {
    let copied = Arc::new(Mutex::new(Vec::new()));
    let copies = Arc::clone(&copied);
    let attachment = NativeAttachment::start(move |request| {
        if let NativeClipboardRequest::WriteText(text) = request {
            copies.lock().unwrap().push(text);
        }
        Ok(None)
    })
    .await;
    let applied = || attachment.server.served("applied");
    attachment.output(1, "seen").await;
    eventually("the first output", || attachment.shows().1.contains("seen")).await;
    attachment.hide().await;
    let drawn = attachment.drawn();

    for revision in 1..=20_u64 {
        attachment
            .output(revision + 1, &format!("unseen {revision}"))
            .await;
        let surfaces = attachment.watch.surfaces.get().unwrap();
        publish_test_panel(surfaces, revision, false);
        eventually("the output applied", || {
            applied() > usize::try_from(revision).unwrap()
        })
        .await;
    }
    attachment.server.has_two_panes();
    let hydrated = attachment.server.served("attach-snapshot-state");
    attachment
        .server
        .announce(pane_events::PaneEvent::AttachViewChanged {
            context_id: Some(FAKE_CONTEXT),
            session_id: FAKE_SESSION,
            revision: 1,
            components: vec![pane_events::AttachViewComponent::Layout],
        })
        .await;
    eventually("the new layout", || {
        attachment.server.served("attach-snapshot-state") > hydrated
    })
    .await;
    attachment.output(22, "unseen 21").await;
    eventually("the last output applied", || applied() > 21).await;
    attachment.settle().await;
    assert_eq!(attachment.drawn(), drawn, "nothing is drawn unseen");
    assert_eq!(
        copied.lock().unwrap().last().map(String::as_str),
        Some("unseen 21")
    );

    attachment.send(NativeAttachEvent::Visibility {
        visible: true,
        guessed: false,
    });
    eventually("the view as it is now", || attachment.drawn() > drawn).await;
    let shown = attachment.shows().1;
    assert!(
        shown.contains("unseen 21") && shown.contains("panel"),
        "{shown}"
    );
    attachment.settle().await;
    assert_eq!(attachment.drawn(), drawn + 1);
    attachment.end().await;
}

/// Losing the keyboard hides nothing. That a window is covered may never be taken back, but one
/// that gets the keyboard or the pointer is seen; and a host that asks for a frame gets it.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_view_is_drawn_when_something_says_that_it_is_seen() {
    use bmux_frontend_runtime::input::{InputEvent, PhysicalPoint};
    let attachment = NativeAttachment::start(no_clipboard).await;
    attachment.send(NativeAttachEvent::Input(InputEvent::Focus(false)));
    attachment.output(1, "without the keyboard").await;
    eventually("a frame without the keyboard", || {
        attachment.shows().1.contains("without the keyboard")
    })
    .await;
    let position = PhysicalPoint { x: 1.0, y: 1.0 };
    let retry = NativeAttachEvent::RetryPresentation {
        viewport_generation: 1,
    };
    let signs = [
        (NativeAttachEvent::Input(InputEvent::Focus(true)), true),
        (
            NativeAttachEvent::Input(InputEvent::PointerMoved { position }),
            true,
        ),
        (retry, false),
    ];
    for (sequence, (sign, seen)) in (2..).step_by(2).zip(signs) {
        attachment.hide().await;
        let text = format!("covered {sequence}");
        attachment.output(sequence, &text).await;
        attachment.settle().await;
        assert!(!attachment.shows().1.contains(&text));
        attachment.send(sign);
        eventually("the view", || attachment.shows().1.contains(&text)).await;
        let text = format!("then {sequence}");
        attachment.output(sequence + 1, &text).await;
        attachment.settle().await;
        assert_eq!(attachment.shows().1.contains(&text), seen, "{text}");
        attachment.send(NativeAttachEvent::Visibility {
            visible: true,
            guessed: false,
        });
        eventually("the view", || attachment.shows().1.contains(&text)).await;
    }
    attachment.end().await;
}

/// Wayland compositors only go silent for a window nobody sees. That may be wrong.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_that_only_seems_hidden_is_drawn_now_and_then_if_there_is_news() {
    use bmux_clients_plugin_api::clients_view_visibility_v1::client::SetViewVisibleRequest;
    let attachment = NativeAttachment::with_clipboard().await;
    attachment.output(1, "seen").await;
    eventually("the view", || attachment.shows().1.contains("seen")).await;
    attachment.send(NativeAttachEvent::Visibility {
        visible: false,
        guessed: true,
    });
    eventually("the hidden view reported", || {
        let told = attachment
            .server
            .asked::<SetViewVisibleRequest>("set-view-visible");
        told.last().is_some_and(|request| !request.visible)
    })
    .await;
    let drawn = attachment.drawn();
    let begun = Instant::now();
    let mut sequence = 1;
    while begun.elapsed() < Duration::from_secs(4) {
        sequence += 1;
        attachment
            .output(sequence, &format!("news {sequence}."))
            .await;
        switchy_async::time::sleep(Duration::from_millis(50)).await;
    }
    let drawn = attachment.drawn() - drawn;
    assert!((2..=5).contains(&drawn), "{drawn} frames in 4 s");
    let last = format!("news {sequence}.");
    eventually("the last news", || attachment.shows().1.contains(&last)).await;

    // A frame put off just now is drawn within that time, and nothing after it.
    switchy_async::time::sleep(Duration::from_millis(1500)).await;
    attachment.settle().await;
    let passes = idle_passes(&attachment.watch.passes, "a window that seems hidden").await;
    assert!(passes <= 2, "{passes}");
    attachment.end().await;
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_window_sleeps_shown_hidden_and_on_a_new_connection() {
    let attachment = NativeAttachment::with_clipboard().await;
    attachment.settle().await;
    let passes = idle_passes(&attachment.watch.passes, "a window").await;
    assert!(passes <= 2, "{passes}");

    attachment.hide().await;
    attachment.output(1, "unseen").await;
    attachment.settle().await;
    let passes = idle_passes(&attachment.watch.passes, "a frame owed to a hidden window").await;
    assert!(passes <= 2, "{passes}");

    attachment.lose_connection().await;
    attachment.send(NativeAttachEvent::Visibility {
        visible: true,
        guessed: false,
    });
    let _server = attachment.reconnect().await;
    attachment.settle().await;
    let passes = idle_passes(&attachment.watch.passes, "a new connection").await;
    assert!(passes <= 2, "{passes}");
    attachment.end().await;
}

// ── Input barriers, and calls that failed ───────────────────────────────

fn barrier() -> attach_terminal_commands::InputProducerBarrierV2 {
    attach_terminal_commands::InputProducerBarrierV2 {
        pane_id: FAKE_PANE,
        nonce: Uuid::from_u128(0xba),
        generation: 1,
        entering: true,
    }
}

fn acknowledged(server: &FakeAttachServer) -> Vec<bool> {
    server
        .asked::<attach_terminal_commands::client::AcknowledgeInputProducerBarrierV2Request>(
            "acknowledge-input-producer-barrier-v2",
        )
        .into_iter()
        .map(|request| request.supported)
        .collect()
}

async fn barriers_changed(server: &FakeAttachServer) {
    server
        .publish(
            bmux_pane_runtime_plugin_api::PRODUCER_BARRIERS_CHANGED_KIND,
            Vec::new(),
        )
        .await;
}

/// Held input is only a slow read of the barriers. It goes on where it was once they settle.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_attachment_sleeps_while_its_input_is_held() {
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    let attachment = QuietAttachment::start(BmuxConfig::default()).await;
    let server = &attachment.server;
    server.answer("pane-direct-input", pane_takes_input());
    server.barriers(vec![barrier()]);
    barriers_changed(server).await;
    eventually("the acknowledgment", || acknowledged(server) == [true]).await;
    let passes = attachment.idle_passes("its input held").await;
    // One read a second: its timer, its request and its answer.
    assert!(passes <= 36, "{passes}");
    assert_eq!(acknowledged(server), [true], "acknowledged once");

    let key = Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
    attachment.handle.send_event(key).unwrap();
    attachment.settle().await;
    assert_eq!(server.inputs(), [], "held");
    server.barriers(Vec::new());
    barriers_changed(server).await;
    eventually("the key", || {
        server.inputs() == [(FAKE_PANE, b"x".to_vec())]
    })
    .await;
    attachment.end().await;
}

/// A window takes no part in private input: it says so at once, and its keys go on.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_declines_private_input_at_once_and_goes_on() {
    let attachment = NativeAttachment::start(no_clipboard).await;
    attachment.server.barriers(vec![barrier()]);
    barriers_changed(&attachment.server).await;
    eventually("the answer", || {
        !acknowledged(&attachment.server).is_empty()
    })
    .await;
    assert!(!acknowledged(&attachment.server).contains(&true));
    attachment.key("x");
    eventually("the key", || !attachment.server.inputs().is_empty()).await;
    attachment.end().await;
}

/// A server that is too busy for a resync is asked ever less often.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_attachment_sleeps_between_resyncs_that_fail() {
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    let mut attachment = QuietAttachment::start(BmuxConfig::default()).await;
    for operation in ["attach-layout-state", "attach-snapshot-state"] {
        attachment.server.answer(operation, FakeAnswer::Unavailable);
    }
    attachment.layout_changed().await;
    eventually("some resyncs", || {
        attachment.server.served("attach-snapshot-state") > 4
    })
    .await;
    let passes = attachment.idle_passes("a server too busy to resync").await;
    assert!(passes <= 20, "{passes}");
    attachment.end().await;
}

/// A subscription that failed says nothing about the next one: it is asked for again without
/// anything else happening, and paced as before.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_subscription_to_output_is_asked_for_again() {
    use bmux_pane_runtime_plugin_api::attach_paced_frames_v1::client::SubscribeRequest;
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    let mut attachment = QuietAttachment::start(BmuxConfig::default()).await;
    attachment
        .server
        .answer("subscribe", FakeAnswer::Unavailable);
    let before = attachment.server.served("subscribe");
    attachment.split().await;
    eventually("two more tries", || {
        attachment.server.served("subscribe") >= before + 2
    })
    .await;
    attachment.server.quiet();
    let failed = attachment.server.served("subscribe");
    eventually("another try", || {
        attachment.server.served("subscribe") > failed
    })
    .await;
    attachment.settle().await;
    let asked = attachment.server.asked::<SubscribeRequest>("subscribe");
    assert_eq!(
        BTreeSet::from_iter(asked.last().unwrap().pane_ids.iter().copied()),
        BTreeSet::from([FAKE_PANE, SECOND_PANE])
    );
    assert_eq!(attachment.server.served("attach-pane-frame-push"), 0);
    let passes = attachment.idle_passes("both panes pushed").await;
    assert!(passes <= 2, "{passes}");
    assert_eq!(attachment.server.served("subscribe"), asked.len());
    attachment.end().await;
}

fn catalog(
    revision: u64,
    session_id: Uuid,
) -> bmux_control_catalog_plugin_api::control_catalog_state::Snapshot {
    use bmux_control_catalog_plugin_api::control_catalog_state as catalog;
    catalog::Snapshot {
        revision,
        sessions: Vec::new(),
        contexts: Vec::new(),
        context_session_bindings: vec![catalog::ContextSessionBinding {
            context_id: FAKE_CONTEXT,
            session_id,
        }],
    }
}

async fn catalog_changed(server: &FakeAttachServer, revision: u64, full_resync: bool) {
    use bmux_control_catalog_plugin_api::control_catalog_events as events;
    let event = events::CatalogEvent::Changed {
        revision,
        scopes: Vec::new(),
        full_resync,
    };
    server
        .publish(
            events::EVENT_KIND.as_str(),
            serde_json::to_vec(&event).unwrap(),
        )
        .await;
}

/// Reading a changed catalog holds up nothing: keys go on to the pane. A read that failed is
/// repeated, and the context then followed to the session it is in now.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_catalog_is_read_beside_the_keys_until_it_comes() {
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    let attachment = QuietAttachment::start(BmuxConfig::default()).await;
    let server = &attachment.server;
    server.answer("pane-direct-input", pane_takes_input());
    server.answer("snapshot", FakeAnswer::Silence);
    let before = server.served("snapshot");
    catalog_changed(server, 7, false).await;
    eventually("a read left unanswered", || {
        server.served("snapshot") > before
    })
    .await;
    let pressed = switchy_time::instant_now();
    let key = Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
    attachment.handle.send_event(key).unwrap();
    eventually("the key", || {
        server.inputs() == [(FAKE_PANE, b"x".to_vec())]
    })
    .await;
    // Not only once the read was given up, after minutes.
    assert!(
        switchy_time::instant_now().saturating_duration_since(pressed) < Duration::from_secs(30)
    );
    attachment.end().await;

    let attachment = QuietAttachment::start(BmuxConfig::default()).await;
    let server = &attachment.server;
    server.answer("snapshot", FakeAnswer::Refuse);
    let (before, opened) = (server.served("snapshot"), server.served("attach-open"));
    catalog_changed(server, 7, false).await;
    eventually("two more reads", || server.served("snapshot") >= before + 2).await;
    let moved = bmux_plugin_sdk::encode_service_message(&catalog(7, Uuid::from_u128(0x5e56)));
    server.answer("snapshot", FakeAnswer::Reply(moved.unwrap()));
    eventually("the other session opened", || {
        server.served("attach-open") > opened
    })
    .await;
    attachment.end().await;
}

/// The catalog of a server that started again counts from the start. What the old one said is
/// not newer than that, also when the first read of it failed.
#[test]
fn a_new_connection_takes_the_catalog_whatever_its_revision() {
    let mut state = view();
    apply_control_catalog_snapshot(&mut state, catalog(9, FAKE_SESSION));
    assert_eq!(state.control_catalog_revision, 9);
    let info = AttachOpenInfo {
        context_id: Some(FAKE_CONTEXT),
        session_id: FAKE_SESSION,
        can_write: true,
    };
    resume_view_after_reconnect(&mut state, info);
    assert!(state.catalog_needs_refresh, "read until an answer comes");
    note_catalog_changed(&mut state, 2, false);
    assert!(state.catalog_needs_reconcile);
    state.catalog_needs_refresh = false;
    apply_background_catalog_snapshot(&mut state, catalog(2, FAKE_SESSION));
    assert_eq!(state.control_catalog_revision, 2);
    // A full resync takes whatever comes, too.
    note_catalog_changed(&mut state, 1, true);
    assert!(state.catalog_needs_refresh);
    apply_background_catalog_snapshot(&mut state, catalog(1, FAKE_SESSION));
    assert_eq!(state.control_catalog_revision, 1);
}

/// The attachment runs with the configuration it was given: entering scrollback reads no other.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn scrollback_freezes_as_the_attachments_own_configuration_says() {
    let _alone = EMBEDDER_FRONTENDS.lock().await;
    let mut config = BmuxConfig::default();
    config.behavior.scrollback.mode = bmux_config::ScrollbackMode::Frozen;
    let attachment = QuietAttachment::start(config).await;
    scroll_into_a_capture(&attachment.server, &attachment.handle).await;
    attachment.end().await;
}

#[path = "live_config_tests.rs"]
mod live_config_tests;
