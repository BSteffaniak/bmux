//! Reconnecting in place: the banner it shows, its backoff, and how it ends.
use super::*;
use std::collections::VecDeque;

/// A terminal whose input arrives at scripted times; records every banner
/// shown, with when.
struct ScriptedHost {
    started: Instant,
    inputs: VecDeque<(Duration, ReconnectInput)>,
    shown: Vec<(Duration, ConnectionBanner)>,
    typed_input_dropped: bool,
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
            typed_input_dropped: false,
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

    fn typed_input_dropped(&mut self) {
        self.typed_input_dropped = true;
    }
}

const fn policy() -> ReconnectPolicy {
    ReconnectPolicy {
        backoff: ReconnectBackoff::fixed(Duration::from_millis(100), Duration::from_millis(400)),
        first_delay: None,
        gone_confirmations: 2,
        ends_when_stopped: None,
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
async fn q_quits_while_attempts_go_on_and_other_keys_are_dropped() {
    let mut host = ScriptedHost::new([
        (50, ReconnectInput::Key('x')),
        (60, ReconnectInput::Repaint),
        (1_550, ReconnectInput::Key('q')),
    ]);
    let mut attempts = 0;
    let end = reconnect_in_place(&mut host, &policy(), false, 0, |attempt| {
        attempts += 1;
        failing_then_ok(u32::MAX)(attempt)
    })
    .await
    .unwrap();
    assert!(matches!(end, ReconnectEnd::Exit(AttachExitReason::Quit)));
    assert_eq!(host.started.elapsed(), Duration::from_millis(1_950));
    assert_eq!(attempts, 6, "attempts went on until q counted");
}

#[switchy_async::test(start_paused = true)]
async fn d_during_a_running_attempt_detaches_locally() {
    let mut host = ScriptedHost::new([(1_000, ReconnectInput::Key('d'))]);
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

/// Input at `inputs` while nothing answers: when it ended reconnecting, and how, or `None` when
/// it had not after a minute.
async fn left(
    inputs: impl IntoIterator<Item = (u64, ReconnectInput)>,
) -> Option<(u128, AttachExitReason)> {
    let mut host = ScriptedHost::new(inputs);
    let started = host.started;
    let policy = policy();
    let ended = switchy_async::time::timeout(
        Duration::from_mins(1),
        reconnect_in_place(&mut host, &policy, false, 0, failing_then_ok(u32::MAX)),
    )
    .await;
    match ended {
        Ok(Ok(ReconnectEnd::Exit(reason))) => Some((started.elapsed().as_millis(), reason)),
        Ok(Ok(ReconnectEnd::Reattached(_))) => panic!("nothing answers"),
        Ok(Err(error)) => panic!("{error:#}"),
        Err(_) => None,
    }
}

/// `text` typed from `at` on, a key every `every` milliseconds.
fn typed(at: u64, every: u64, text: &str) -> Vec<(u64, ReconnectInput)> {
    (0..)
        .map(|index| at + index * every)
        .zip(text.chars().map(|character| match character {
            '\r' => ReconnectInput::Typed,
            character => ReconnectInput::Key(character),
        }))
        .collect()
}

/// Who types as the connection is lost, or goes on without looking, stays: the letters of the
/// banner's keys are part of the text.
#[switchy_async::test(start_paused = true)]
async fn typed_text_with_the_banners_letters_does_not_leave() {
    // Waiting to be read when the connection was lost.
    assert_eq!(left(typed(0, 0, "across-d0q1\r")).await, None);
    // The last letters, and a single one before the banner can have been seen.
    assert_eq!(left(typed(0, 0, "d")).await, None);
    assert_eq!(left(typed(999, 0, "q")).await, None);
    // Under the banner: a word that begins, ends or consists of them, slowly and at once.
    for word in ["quid", "add", "faq", "dd", "qq\r", "dqd", "q\r", "d\r"] {
        for every in [0, 30, 150, 399] {
            assert_eq!(left(typed(5_000, every, word)).await, None, "{word:?}");
        }
    }
    // Pasted, and typed right beside a paste.
    let paste = |at| (at, ReconnectInput::Typed);
    let key = |at, key| (at, ReconnectInput::Key(key));
    assert_eq!(left([paste(5_000)]).await, None);
    assert_eq!(left([paste(5_000), key(5_300, 'q')]).await, None);
    assert_eq!(left([key(5_000, 'd'), paste(5_300)]).await, None);
}

/// A key pressed by itself leaves, once nothing followed it.
#[switchy_async::test(start_paused = true)]
async fn a_banner_key_pressed_alone_leaves() {
    let quit = Some((2_400, AttachExitReason::Quit));
    let detached = Some((2_400, AttachExitReason::Detached));
    assert_eq!(left(typed(2_000, 0, "q")).await, quit);
    assert_eq!(left(typed(2_000, 0, "d")).await, detached);
    // As soon as the banner was seen.
    let soon = Some((1_400, AttachExitReason::Quit));
    assert_eq!(left(typed(1_000, 0, "q")).await, soon);
    // After text that was typed on, and a pause.
    let mut inputs = typed(0, 100, "add quid");
    inputs.extend(typed(2_000, 0, "q"));
    assert_eq!(left(inputs).await, quit);
    // Pressed again and again, or held, it leaves with the third.
    let hammered = Some((2_200, AttachExitReason::Quit));
    assert_eq!(left(typed(2_000, 100, "qqqqq")).await, hammered);
    // Held since before the banner was seen, it was meant for a pane until it is let go.
    assert_eq!(left(typed(0, 30, &"d".repeat(200))).await, None);
    // Input that is not typed does not count against it.
    let inputs = [
        (1_900, ReconnectInput::Ignored),
        (2_000, ReconnectInput::Key('q')),
        (2_050, ReconnectInput::Ignored),
        (2_100, ReconnectInput::Repaint),
    ];
    assert_eq!(left(inputs).await, quit);
}

/// Whether what was typed at `inputs` counts as dropped once the attachment is back, after 5.1 s.
async fn drops(inputs: impl IntoIterator<Item = (u64, ReconnectInput)>) -> bool {
    let mut host = ScriptedHost::new(inputs);
    let end = reconnect_in_place(&mut host, &policy(), false, 0, failing_then_ok(13))
        .await
        .unwrap();
    assert!(matches!(end, ReconnectEnd::Reattached(14)));
    assert_eq!(host.started.elapsed(), Duration::from_millis(5_100));
    host.typed_input_dropped
}

/// Only what was typed for a pane is said to be lost.
#[switchy_async::test(start_paused = true)]
async fn what_was_typed_and_dropped_is_known_once_the_attachment_is_back() {
    assert!(!drops([]).await);
    assert!(!drops([(50, ReconnectInput::Ignored), (60, ReconnectInput::Repaint)]).await);
    assert!(drops(typed(50, 0, "x")).await);
    assert!(drops([(50, ReconnectInput::Typed)]).await);
    assert!(drops(typed(3_000, 100, "quid")).await);
    // A key of the banner's that had not counted yet.
    assert!(!drops(typed(5_000, 0, "q")).await);
}

/// The banner of a view that is out of sync: retrying is at once, leaving is not, and what was
/// pressed before it went away is forgotten.
#[switchy_async::test(start_paused = true)]
async fn a_retry_counts_at_once_and_a_banner_that_went_away_forgets_its_keys() {
    let banner = ConnectionBanner::Stalled {
        reason: "denied".to_owned(),
    };
    let mut presses = BannerPresses::default();
    let shown = Instant::now();
    presses.showing(true, shown);
    assert_eq!(
        presses.typed(&banner, Some('r'), shown),
        Some(BannerAction::Retry)
    );
    let later = shown + Duration::from_secs(5);
    presses.showing(true, later);
    assert_eq!(presses.typed(&banner, Some('q'), later), None);
    assert_eq!(presses.leaving().await, BannerAction::Quit);

    presses.showing(false, later);
    let forgotten = switchy_async::time::timeout(Duration::from_mins(1), presses.leaving()).await;
    assert!(forgotten.is_err());
    // Shown again, it has to be seen again.
    presses.showing(true, later);
    assert_eq!(presses.typed(&banner, Some('q'), later), None);
    let unseen = switchy_async::time::timeout(Duration::from_mins(1), presses.leaving()).await;
    assert!(unseen.is_err());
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

/// A stop on purpose ends the attachment after its limit, with one attempt more just before;
/// `stopped_at` is the attempt that finds it out (0: known before the first).
async fn ends_after_a_stop(stopped_at: u32) {
    let mut host = ScriptedHost::new([]);
    let policy = ReconnectPolicy {
        ends_when_stopped: Some(Duration::from_secs(1)),
        ..policy()
    };
    let started = Instant::now();
    let mut last = Duration::ZERO;
    let end = reconnect_in_place(&mut host, &policy, stopped_at == 0, 0, |attempt| {
        last = attempt.outage;
        let error = bmux_error::err!("no server");
        std::future::ready(Err::<(), _>(ReattachFailure::Retry(
            if attempt.number >= stopped_at {
                error.context(ServerStopped)
            } else {
                error
            },
        )))
    })
    .await
    .unwrap();
    assert!(matches!(
        end,
        ReconnectEnd::Exit(AttachExitReason::ServerStopped)
    ));
    assert_eq!(started.elapsed(), Duration::from_secs(1));
    assert_eq!(last, Duration::from_secs(1));
    let banner = &host.shown.last().expect("a banner").1;
    assert!(matches!(banner, ConnectionBanner::Stopped { .. }));
}

#[switchy_async::test(start_paused = true)]
async fn a_server_stopped_on_purpose_ends_the_attachment_after_a_while() {
    ends_after_a_stop(0).await;
    ends_after_a_stop(2).await;
}

/// Without the limit (`bmux attach`) it waits, and a server that runs again gets it back either way.
#[switchy_async::test(start_paused = true)]
async fn a_stopped_server_that_runs_again_gets_its_attachment_back() {
    for (limit, failures) in [(None, 30), (Some(Duration::from_secs(10)), 5)] {
        let mut host = ScriptedHost::new([]);
        let policy = ReconnectPolicy {
            ends_when_stopped: limit,
            ..policy()
        };
        let end = reconnect_in_place(&mut host, &policy, true, 0, failing_then_ok(failures))
            .await
            .unwrap();
        assert!(matches!(end, ReconnectEnd::Reattached(at) if at == failures + 1));
    }
}
