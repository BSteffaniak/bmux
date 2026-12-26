//! Reconnecting in place: the banner it shows, its backoff, and how it ends.
use super::*;
use std::collections::VecDeque;

/// A terminal whose input arrives at scripted times; records every banner
/// shown, with when.
struct ScriptedHost {
    started: Instant,
    inputs: VecDeque<(Duration, ReconnectInput)>,
    shown: Vec<(Duration, ConnectionBanner)>,
}

impl ScriptedHost {
    fn new(inputs: impl IntoIterator<Item = (u64, ReconnectInput)>) -> Self {
        Self {
            started: Instant::now(),
            inputs: inputs
                .into_iter()
                .map(|(at, input)| (Duration::from_millis(at), input))
                .collect(),
            shown: Vec::new(),
        }
    }

    /// The attempts announced as running now, in order.
    fn attempts_started(&self) -> Vec<(u32, Duration)> {
        self.shown
            .iter()
            .filter_map(|(at, banner)| match banner {
                ConnectionBanner::Reconnecting {
                    attempt,
                    next_in: None,
                    ..
                } => Some((*attempt, *at)),
                _ => None,
            })
            .collect()
    }
}

impl ReconnectHost for ScriptedHost {
    fn next_input(
        &mut self,
    ) -> Pin<Box<dyn Future<Output = bmux_error::Result<ReconnectInput>> + Send + '_>> {
        let started = self.started;
        Box::pin(async move {
            let Some((at, _)) = self.inputs.front() else {
                return std::future::pending().await;
            };
            switchy_async::time::sleep_until(started + *at).await;
            Ok(self.inputs.pop_front().expect("scripted input").1)
        })
    }

    fn show(&mut self, banner: &ConnectionBanner) -> bmux_error::Result<()> {
        self.shown.push((self.started.elapsed(), banner.clone()));
        Ok(())
    }
}

const fn policy() -> ReconnectPolicy {
    ReconnectPolicy {
        backoff: ReconnectBackoff::fixed(Duration::from_millis(100), Duration::from_millis(400)),
        first_delay: None,
        gone_confirmations: 2,
    }
}

/// An attempt that fails `failures` times, then re-admits as `attempt`.
fn failing_then_ok(
    failures: u32,
) -> impl FnMut(AttachReconnectAttempt) -> std::future::Ready<Result<u32, ReattachFailure>> {
    move |attempt| {
        std::future::ready(if attempt.number <= failures {
            Err(ReattachFailure::Retry(bmux_error::err!(
                "connection refused"
            )))
        } else {
            Ok(attempt.number)
        })
    }
}

#[test]
fn a_refused_device_is_marked_as_refused() {
    let failure = |kind: std::io::ErrorKind| {
        bmux_client::ClientError::Transport(bmux_ipc::transport::IpcTransportError::Io(
            std::io::Error::new(kind, "desktop"),
        ))
    };
    assert!(
        connector_connect_error(failure(std::io::ErrorKind::PermissionDenied))
            .downcast_ref::<ReconnectRefused>()
            .is_some()
    );
    assert!(
        connector_connect_error(failure(std::io::ErrorKind::Other))
            .downcast_ref::<ReconnectRefused>()
            .is_none()
    );
}

#[switchy_async::test(start_paused = true)]
async fn attempts_wait_out_the_backoff_and_count_in_the_banner() {
    let mut host = ScriptedHost::new([]);
    let end = reconnect_in_place(&mut host, &policy(), false, 0, failing_then_ok(3))
        .await
        .unwrap();
    assert!(matches!(end, ReconnectEnd::Reattached(4)));
    // 100, 200, 400, then the 400ms cap: each attempt after the one before.
    assert_eq!(
        host.attempts_started(),
        [
            (1, Duration::from_millis(100)),
            (2, Duration::from_millis(300)),
            (3, Duration::from_millis(700)),
            (4, Duration::from_millis(1_100)),
        ]
    );
    // While waiting, the banner says which attempt is next and when.
    assert_eq!(
        host.shown.first().map(|(_, banner)| banner.clone()),
        Some(ConnectionBanner::Reconnecting {
            attempt: 1,
            next_in: Some(Duration::from_millis(100)),
            refused: false,
        })
    );
}

#[switchy_async::test(start_paused = true)]
async fn the_countdown_is_repainted_as_whole_seconds_pass() {
    let mut host = ScriptedHost::new([]);
    let policy = ReconnectPolicy {
        backoff: ReconnectBackoff::fixed(Duration::from_millis(2_500), Duration::from_secs(5)),
        ..policy()
    };
    let end = reconnect_in_place(&mut host, &policy, false, 0, failing_then_ok(0))
        .await
        .unwrap();
    assert!(matches!(end, ReconnectEnd::Reattached(1)));
    let texts: Vec<_> = host
        .shown
        .iter()
        .map(|(at, banner)| (at.as_millis(), banner.text()))
        .collect();
    assert_eq!(
        texts,
        [
            (
                0,
                "connection lost — reconnecting (attempt 1, next in 3s) · q quit · d detach-local"
                    .to_owned()
            ),
            (
                500,
                "connection lost — reconnecting (attempt 1, next in 2s) · q quit · d detach-local"
                    .to_owned()
            ),
            (
                1_500,
                "connection lost — reconnecting (attempt 1, next in 1s) · q quit · d detach-local"
                    .to_owned()
            ),
            (
                2_500,
                "connection lost — reconnecting (attempt 1…) · q quit · d detach-local".to_owned()
            ),
        ]
    );
}

#[switchy_async::test(start_paused = true)]
async fn q_while_waiting_quits_and_other_keys_are_dropped() {
    let mut host = ScriptedHost::new([
        (50, ReconnectInput::Key('x')),
        (60, ReconnectInput::Repaint),
        (150, ReconnectInput::Key('q')),
    ]);
    let mut attempts = 0;
    let end = reconnect_in_place(&mut host, &policy(), false, 0, |attempt| {
        attempts += 1;
        failing_then_ok(u32::MAX)(attempt)
    })
    .await
    .unwrap();
    assert!(matches!(end, ReconnectEnd::Exit(AttachExitReason::Quit)));
    assert_eq!(attempts, 1, "one attempt ran before q");
}

#[switchy_async::test(start_paused = true)]
async fn d_during_a_running_attempt_detaches_locally() {
    let mut host = ScriptedHost::new([(500, ReconnectInput::Key('d'))]);
    let end = reconnect_in_place(&mut host, &policy(), false, 0, |_| {
        std::future::pending::<Result<(), ReattachFailure>>()
    })
    .await
    .unwrap();
    assert!(matches!(
        end,
        ReconnectEnd::Exit(AttachExitReason::Detached)
    ));
}

#[switchy_async::test(start_paused = true)]
async fn a_closed_terminal_ends_reconnecting_its_way() {
    let mut host =
        ScriptedHost::new([(10, ReconnectInput::Closed(AttachExitReason::StreamClosed))]);
    let end = reconnect_in_place(&mut host, &policy(), false, 0, failing_then_ok(0))
        .await
        .unwrap();
    assert!(matches!(
        end,
        ReconnectEnd::Exit(AttachExitReason::StreamClosed)
    ));
}

#[switchy_async::test(start_paused = true)]
async fn a_session_gone_after_reconnecting_ends_with_the_gone_banner() {
    let mut host = ScriptedHost::new([]);
    let end = reconnect_in_place(&mut host, &policy(), false, 0, |_| {
        std::future::ready(Err::<(), _>(ReattachFailure::Gone))
    })
    .await
    .unwrap();
    assert!(matches!(
        end,
        ReconnectEnd::Exit(AttachExitReason::SessionGone)
    ));
    assert_eq!(
        host.shown.last().map(|(_, banner)| banner),
        Some(&ConnectionBanner::Gone)
    );
    // Concluded on the second answer in a row, after a backoff.
    assert_eq!(
        host.attempts_started(),
        [
            (1, Duration::from_millis(100)),
            (2, Duration::from_millis(300)),
        ]
    );
}

/// A server back before it restored its sessions answers "not found" once;
/// that alone does not end the attachment.
#[switchy_async::test(start_paused = true)]
async fn one_gone_answer_is_not_proof_the_session_is_gone() {
    let mut host = ScriptedHost::new([]);
    let end = reconnect_in_place(&mut host, &policy(), false, 0, |attempt| {
        // Gone, refused, gone, then back: a failure between gone answers
        // starts the count again.
        std::future::ready(match attempt.number {
            1 | 3 => Err(ReattachFailure::Gone),
            2 => Err(ReattachFailure::Retry(bmux_error::err!(
                "connection refused"
            ))),
            number => Ok(number),
        })
    })
    .await
    .unwrap();
    assert!(matches!(end, ReconnectEnd::Reattached(4)));
    assert!(
        host.shown
            .iter()
            .all(|(_, banner)| *banner != ConnectionBanner::Gone)
    );
}

/// A reopen the provider calls hopeless ends the attachment with its reason, once a second
/// attempt says the same; any other failure is tried again.
#[switchy_async::test(start_paused = true)]
async fn a_reopen_that_cannot_succeed_ends_with_its_reason() {
    use bmux_client::AttachProviderError;
    let provider_id = || "test".to_string();
    let mut host = ScriptedHost::new([]);
    let result = reconnect_in_place(&mut host, &policy(), false, 0, |attempt| {
        let error = match attempt.number {
            1 | 3 | 4 => AttachProviderError::Unrecoverable {
                provider_id: provider_id(),
                reason: "workspace 'dev' was not found".to_string(),
            },
            _ => AttachProviderError::OpenFailed {
                provider_id: provider_id(),
                reason: "no quorum".to_string(),
            },
        };
        std::future::ready(Err::<(), _>(ReattachFailure::of_reopen(error.into())))
    })
    .await;
    let Err(error) = result else {
        panic!("the attachment ends with an error");
    };
    assert!(
        format!("{error:#}").contains("workspace 'dev' was not found"),
        "{error:#}"
    );
    assert_eq!(host.attempts_started().len(), 4);
}

/// Reconnecting never runs out of attempts: only the user (or the session
/// ending) stops it.
#[switchy_async::test(start_paused = true)]
async fn attempts_never_run_out() {
    let mut host = ScriptedHost::new([]);
    let end = reconnect_in_place(&mut host, &policy(), false, 0, failing_then_ok(500))
        .await
        .unwrap();
    assert!(matches!(end, ReconnectEnd::Reattached(501)));
    assert_eq!(host.attempts_started().len(), 501);
}

/// A host that refuses this device is retried (pairing it again resumes the
/// attachment), and the banner says why the attempts fail.
#[switchy_async::test(start_paused = true)]
async fn a_refused_device_keeps_retrying_and_says_so() {
    let mut host = ScriptedHost::new([]);
    let end = reconnect_in_place(&mut host, &policy(), false, 0, |attempt| {
        std::future::ready(if attempt.number <= 3 {
            Err(ReattachFailure::Retry(
                bmux_error::err!("device revoked").context(ReconnectRefused),
            ))
        } else {
            Ok(attempt.number)
        })
    })
    .await
    .unwrap();
    assert!(matches!(end, ReconnectEnd::Reattached(4)));
    let refused_attempts: Vec<_> = host
        .shown
        .iter()
        .filter_map(|(_, banner)| match banner {
            ConnectionBanner::Reconnecting {
                attempt,
                next_in: None,
                refused,
            } => Some((*attempt, *refused)),
            _ => None,
        })
        .collect();
    assert_eq!(
        refused_attempts,
        [(1, false), (2, true), (3, true), (4, true)]
    );
}

#[switchy_async::test(start_paused = true)]
async fn the_first_attempt_waits_as_long_as_the_other_side_asked() {
    let mut host = ScriptedHost::new([]);
    let policy = ReconnectPolicy {
        first_delay: Some(Duration::from_millis(1_234)),
        ..policy()
    };
    let mut seen = Vec::new();
    let end = reconnect_in_place(&mut host, &policy, true, 0, |attempt| {
        seen.push(attempt);
        failing_then_ok(1)(attempt)
    })
    .await
    .unwrap();
    assert!(matches!(end, ReconnectEnd::Reattached(2)));
    assert_eq!(
        host.attempts_started(),
        [
            (1, Duration::from_millis(1_234)),
            (2, Duration::from_millis(1_434)),
        ]
    );
    assert!(seen.iter().all(|attempt| attempt.server_stopped));
    assert_eq!(seen[1].backoff, Duration::from_millis(200));
    assert_eq!(seen[1].outage, Duration::from_millis(1_434));
}
