//! Pane-owned raw input capture barriers. Legacy suppression is absorbing; v2
//! restores only after matching producer acknowledgments and a FIFO PTY fence.
//!
//! A successful acquisition proves only BMUX raw-pane recording suppression. It
//! does not attest to external recorders, or permit a frontend to skip its ingress
//! drain/focus barrier. No timer automatically re-enables recording.
use std::collections::{BTreeMap, BTreeSet};
use switchy_thread::sync::Mutex;
use switchy_uuid::Uuid;

/// One activation's capture barriers and producer membership, owned by its
/// host handles (never process-wide).
#[derive(Default)]
pub(crate) struct PrivateInputState {
    suppressed: Mutex<BTreeSet<Uuid>>,
    producers: Mutex<BTreeMap<Uuid, ProducerState>>,
}

/// Serialize acknowledgment with every raw-input recording copy.
pub(crate) fn suppress(host: &crate::runtime::PaneRuntimeHost, pane_id: Uuid) -> bool {
    let Ok(mut panes) = host.private_input().producers.lock() else {
        return false;
    };
    if panes
        .get(&pane_id)
        .is_some_and(|state| state.active_nonce.is_some() || state.blocked)
    {
        return false;
    }
    let suppressed = host
        .private_input()
        .suppressed
        .lock()
        .is_ok_and(|mut panes| {
            if !panes.contains(&pane_id) && panes.len() >= 4096 {
                return false;
            }
            panes.insert(pane_id);
            true
        });
    // This suppression is absorbing, whatever a v2 attempt left behind: no
    // later v2 request may take the pane over, nor its exit restore it.
    if suppressed && let Some(state) = panes.get_mut(&pane_id) {
        state.unrestorable = false;
        state.ended_nonce = None;
    }
    suppressed
}

/// Hold the barrier through copying and recording. Poison fails closed.
pub(crate) fn with_capture_barrier<T>(
    host: &crate::runtime::PaneRuntimeHost,
    pane_id: Uuid,
    input: impl FnOnce(bool) -> T,
) -> Option<T> {
    let panes = host.private_input().suppressed.lock().ok()?;
    let result = input(!panes.contains(&pane_id));
    drop(panes);
    Some(result)
}

#[derive(Default)]
struct ProducerState {
    members: BTreeSet<Uuid>,
    blocked: bool,
    /// The private interval every member acknowledged: no other producer is
    /// admitted while it lasts.
    active_nonce: Option<Uuid>,
    /// An interval that ended because its last producer left. Its program
    /// may still send the exit it owes.
    ended_nonce: Option<Uuid>,
    /// Recording is suppressed by a v2 request that did not settle (or whose
    /// interval's last producer left), and stays so. Unlike a legacy
    /// suppression, a later v2 request may still enter.
    unrestorable: bool,
    generation: u64,
    barrier: Option<ProducerBarrier>,
}
struct ProducerBarrier {
    nonce: Uuid,
    entering: bool,
    expected: BTreeSet<Uuid>,
    acknowledged: BTreeSet<Uuid>,
    denied: bool,
}

/// Why producers were not admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProducerRefusal {
    /// A pane is in a private interval the client is not part of.
    PrivateInterval,
    /// The bounded producer table is full, or unusable.
    Unavailable,
}

impl From<ProducerRefusal> for bmux_pane_runtime_state::SessionRuntimeError {
    fn from(refusal: ProducerRefusal) -> Self {
        match refusal {
            ProducerRefusal::PrivateInterval => Self::PrivateInput,
            ProducerRefusal::Unavailable => Self::InputProducersFull,
        }
    }
}

/// Membership mutation invalidates any proof in flight; unknown producers cannot inherit it.
pub(crate) fn register_producer(
    host: &crate::runtime::PaneRuntimeHost,
    pane: Uuid,
    client: Uuid,
) -> Result<(), ProducerRefusal> {
    register_producers(host, &[pane], client)
}

/// Admit all panes atomically: a denied pane must not leave partial membership.
pub(crate) fn register_producers(
    host: &crate::runtime::PaneRuntimeHost,
    requested: &[Uuid],
    client: Uuid,
) -> Result<(), ProducerRefusal> {
    let mut panes = host
        .private_input()
        .producers
        .lock()
        .map_err(|_| ProducerRefusal::Unavailable)?;
    let requested = requested.iter().copied().collect::<BTreeSet<_>>();
    let new_panes = requested
        .iter()
        .filter(|pane| !panes.contains_key(pane))
        .count();
    let joined = || {
        requested
            .iter()
            .filter_map(|pane| panes.get(pane))
            .filter(|state| !state.members.contains(&client))
    };
    if joined().any(|state| state.active_nonce.is_some()) {
        return Err(ProducerRefusal::PrivateInterval);
    }
    if panes.len() + new_panes > 4096 || joined().any(|state| state.members.len() >= 256) {
        return Err(ProducerRefusal::Unavailable);
    }
    for pane in requested {
        let state = panes.entry(pane).or_default();
        if state.members.insert(client)
            && let Some(barrier) = &mut state.barrier
        {
            barrier.denied = true;
        }
    }
    Ok(())
}

/// Detachment revokes admission everywhere but in the panes the client is
/// still attached to (`keep`), never execution lifetime or private
/// suppression. Panes shown from another session are joined on input, so
/// only the whole table names every pane a client produces for.
///
/// An interval whose last producer leaves ends: nothing is left to keep out,
/// and a sole client that reconnects under a new identity must be admitted
/// to its own session. Recording stays suppressed for good.
pub(crate) fn retain_producer(
    host: &crate::runtime::PaneRuntimeHost,
    client: Uuid,
    keep: &BTreeSet<Uuid>,
) {
    let Ok(mut panes) = host.private_input().producers.lock() else {
        return;
    };
    for (pane, state) in panes.iter_mut() {
        if keep.contains(pane) || !state.members.remove(&client) {
            continue;
        }
        if let Some(barrier) = &mut state.barrier {
            barrier.denied = true;
        }
        if state.members.is_empty()
            && let Some(nonce) = state.active_nonce.take()
        {
            state.ended_nonce = Some(nonce);
            state.unrestorable = true;
        }
    }
}

#[cfg(test)]
pub(crate) fn unregister_producer(host: &crate::runtime::PaneRuntimeHost, client: Uuid) {
    retain_producer(host, client, &BTreeSet::new());
}

/// Start a barrier. Every refusal is decided before admission is blocked, so
/// a refused request leaves input as it was.
pub(crate) fn begin_barrier(
    host: &crate::runtime::PaneRuntimeHost,
    pane: Uuid,
    nonce: Uuid,
    entering: bool,
) -> Option<u64> {
    let mut panes = host.private_input().producers.lock().ok()?;
    let state = panes.get_mut(&pane)?;
    // No producer could acknowledge an empty membership: refuse it outright.
    if state.barrier.is_some()
        || state.members.is_empty()
        || (entering && state.active_nonce.is_some())
        || (!entering && state.active_nonce != Some(nonce) && state.ended_nonce != Some(nonce))
    {
        return None;
    }
    let generation = state.generation.checked_add(1)?;
    if entering {
        let Ok(mut suppressed) = host.private_input().suppressed.lock() else {
            return None;
        };
        // Never restore legacy/foreign suppression under a v2 receipt. What
        // an earlier v2 request left suppressed is not foreign: this one
        // needs every acknowledgment anew, and its exit restores nothing.
        if !state.unrestorable {
            if suppressed.contains(&pane) || suppressed.len() >= 4096 {
                return None;
            }
            suppressed.insert(pane);
        }
    }
    state.blocked = true;
    state.generation = generation;
    state.barrier = Some(ProducerBarrier {
        nonce,
        entering,
        expected: state.members.clone(),
        acknowledged: BTreeSet::new(),
        denied: false,
    });
    let generation = state.generation;
    let members = state.members.clone();
    drop(panes);
    crate::handlers::output_push::producer_barriers_changed(host, members);
    Some(generation)
}

pub(crate) fn pending_barriers(
    host: &crate::runtime::PaneRuntimeHost,
    client: Uuid,
) -> Vec<bmux_pane_runtime_plugin_api::attach_runtime_commands::InputProducerBarrierV2> {
    let Ok(panes) = host.private_input().producers.lock() else {
        return Vec::new();
    };
    // Every registered producer remains listed until the complete barrier settles,
    // including after its own acknowledgment, so it stays paused until peers drain.
    panes
        .iter()
        .filter_map(|(pane, state)| {
            let barrier = state.barrier.as_ref()?;
            barrier.expected.contains(&client).then_some(
                bmux_pane_runtime_plugin_api::attach_runtime_commands::InputProducerBarrierV2 {
                    pane_id: *pane,
                    nonce: barrier.nonce,
                    generation: state.generation,
                    entering: barrier.entering,
                },
            )
        })
        .take(256)
        .collect()
}

pub(crate) fn acknowledge_producer(
    host: &crate::runtime::PaneRuntimeHost,
    pane: Uuid,
    nonce: Uuid,
    generation: u64,
    client: Uuid,
    supported: bool,
) -> bool {
    let Ok(mut panes) = host.private_input().producers.lock() else {
        return false;
    };
    let Some(state) = panes.get_mut(&pane) else {
        return false;
    };
    if state.generation != generation {
        return false;
    }
    let Some(barrier) = &mut state.barrier else {
        return false;
    };
    if barrier.nonce != nonce || !barrier.expected.contains(&client) {
        return false;
    }
    if !supported {
        barrier.denied = true;
    }
    barrier.acknowledged.insert(client);
    !barrier.denied
}

/// How far a barrier's acknowledgments are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BarrierProgress {
    /// Producers still have to answer; how many.
    Waiting(usize),
    /// Every producer acknowledged.
    Ready,
    /// It can no longer succeed: a producer refused, or the membership
    /// changed, or the pane is gone.
    Denied,
}

pub(crate) fn barrier_progress(
    host: &crate::runtime::PaneRuntimeHost,
    pane: Uuid,
    nonce: Uuid,
    generation: u64,
) -> BarrierProgress {
    let Ok(panes) = host.private_input().producers.lock() else {
        return BarrierProgress::Denied;
    };
    let Some((state, barrier)) = panes
        .get(&pane)
        .filter(|state| state.generation == generation)
        .and_then(|state| Some((state, state.barrier.as_ref()?)))
    else {
        return BarrierProgress::Denied;
    };
    if barrier.nonce != nonce || barrier.denied || barrier.expected != state.members {
        BarrierProgress::Denied
    } else if barrier.acknowledged == barrier.expected {
        BarrierProgress::Ready
    } else {
        BarrierProgress::Waiting(barrier.expected.difference(&barrier.acknowledged).count())
    }
}

#[cfg(test)]
fn barrier_ready(
    host: &crate::runtime::PaneRuntimeHost,
    pane: Uuid,
    nonce: Uuid,
    generation: u64,
) -> bool {
    barrier_progress(host, pane, nonce, generation) == BarrierProgress::Ready
}

/// Consume an exact producer proof. Failure keeps admission blocked and recording suppressed.
pub(crate) fn finish_barrier(
    host: &crate::runtime::PaneRuntimeHost,
    pane: Uuid,
    nonce: Uuid,
    generation: u64,
) -> bool {
    let Ok(mut panes) = host.private_input().producers.lock() else {
        return false;
    };
    let Some(state) = panes.get_mut(&pane) else {
        return false;
    };
    let Some(barrier) = &state.barrier else {
        return false;
    };
    if generation != state.generation
        || nonce != barrier.nonce
        || barrier.denied
        || barrier.expected != state.members
        || barrier.acknowledged != barrier.expected
    {
        return false;
    }
    if !barrier.entering && !state.unrestorable && !restore_recording(host, pane) {
        return false;
    }
    state.active_nonce = barrier.entering.then_some(nonce);
    state.ended_nonce = None;
    let members = barrier.expected.clone();
    state.barrier = None;
    state.blocked = false;
    drop(panes);
    crate::handlers::output_push::producer_barriers_changed(host, members);
    true
}

/// End a barrier that did not settle: admission reopens (input fails open)
/// while recording stays suppressed (it fails closed, for good), and the
/// pane's private state is what it was before the request. A later request
/// may still enter.
pub(crate) fn abort_barrier(
    host: &crate::runtime::PaneRuntimeHost,
    pane: Uuid,
    nonce: Uuid,
    generation: u64,
) {
    let Ok(mut panes) = host.private_input().producers.lock() else {
        return;
    };
    let Some(state) = panes.get_mut(&pane) else {
        return;
    };
    if state.generation != generation
        || state
            .barrier
            .as_ref()
            .is_none_or(|barrier| barrier.nonce != nonce)
    {
        return;
    }
    let mut members = BTreeSet::new();
    if let Some(barrier) = state.barrier.take() {
        members = barrier.expected;
        state.unrestorable |= barrier.entering;
    }
    state.blocked = false;
    drop(panes);
    crate::handlers::output_push::producer_barriers_changed(host, members);
}

/// A closed pane's producer membership and barrier go with it, so the
/// bounded table never fills with panes that no longer exist. Recording
/// suppression stays: it is absorbing.
pub(crate) fn forget_pane(host: &crate::runtime::PaneRuntimeHost, pane: Uuid) {
    let removed = host
        .private_input()
        .producers
        .lock()
        .ok()
        .and_then(|mut panes| panes.remove(&pane));
    if let Some(barrier) = removed.and_then(|state| state.barrier) {
        crate::handlers::output_push::producer_barriers_changed(host, barrier.expected);
    }
}

pub(crate) fn restore_recording(host: &crate::runtime::PaneRuntimeHost, pane: Uuid) -> bool {
    host.private_input()
        .suppressed
        .lock()
        .is_ok_and(|mut panes| panes.remove(&pane))
}

/// Hold admission proof until the input has been enqueued, serializing with barriers.
pub(crate) fn with_producer_admission<T>(
    host: &crate::runtime::PaneRuntimeHost,
    pane: Uuid,
    client: Uuid,
    input: impl FnOnce() -> T,
) -> Option<T> {
    let panes = host.private_input().producers.lock().ok()?;
    let state = panes.get(&pane)?;
    if state.blocked || !state.members.contains(&client) {
        return None;
    }
    let result = input();
    drop(panes);
    Some(result)
}

#[cfg(test)]
fn while_capture_allowed<T>(
    host: &crate::runtime::PaneRuntimeHost,
    pane_id: Uuid,
    record: impl FnOnce() -> T,
) -> Option<T> {
    with_capture_barrier(host, pane_id, |capture| capture.then(record)).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn multipane_admission_failure_does_not_register_other_panes() {
        let host = crate::runtime::PaneRuntimeHost::detached();
        let host = &host;
        let open = crate::ids::new_uuid();
        let private = crate::ids::new_uuid();
        let owner = crate::ids::new_uuid();
        let newcomer = crate::ids::new_uuid();
        let nonce = crate::ids::new_uuid();
        register_producer(host, private, owner).unwrap();
        let generation = begin_barrier(host, private, nonce, true).unwrap();
        assert!(acknowledge_producer(
            host, private, nonce, generation, owner, true
        ));
        assert!(finish_barrier(host, private, nonce, generation));
        assert_eq!(
            register_producers(host, &[open, private], newcomer),
            Err(ProducerRefusal::PrivateInterval)
        );
        assert!(with_producer_admission(host, open, newcomer, || ()).is_none());
        assert!(with_producer_admission(host, private, newcomer, || ()).is_none());
    }

    #[test]
    fn detached_producer_invalidates_inflight_proof_without_releasing_suppression() {
        let host = crate::runtime::PaneRuntimeHost::detached();
        let host = &host;
        let pane = crate::ids::new_uuid();
        let client = crate::ids::new_uuid();
        let nonce = crate::ids::new_uuid();
        register_producer(host, pane, client).unwrap();
        let generation = begin_barrier(host, pane, nonce, true).unwrap();
        assert!(acknowledge_producer(
            host, pane, nonce, generation, client, true
        ));
        unregister_producer(host, client);
        assert!(!finish_barrier(host, pane, nonce, generation));
        assert!(with_producer_admission(host, pane, client, || ()).is_none());
        assert!(while_capture_allowed(host, pane, || ()).is_none());
    }

    #[test]
    fn acknowledgment_serializes_after_inflight_recording() {
        let host = crate::runtime::PaneRuntimeHost::detached();
        let (recorder_host, owner_host) = (host.clone(), host.clone());
        let host = &host;
        let pane = crate::ids::new_uuid();
        let (entered_tx, entered_rx) = switchy_thread::sync::mpsc::channel();
        let (release_tx, release_rx) = switchy_thread::sync::mpsc::channel();
        let recorder = switchy_thread::thread::spawn(move || {
            with_capture_barrier(&recorder_host, pane, |capture| {
                assert!(capture);
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            })
        });
        entered_rx.recv().unwrap();
        let (ack_tx, ack_rx) = switchy_thread::sync::mpsc::channel();
        let owner = switchy_thread::thread::spawn(move || {
            ack_tx.send(suppress(&owner_host, pane)).unwrap();
        });
        assert!(matches!(
            ack_rx.try_recv(),
            Err(switchy_thread::sync::mpsc::TryRecvError::Empty)
        ));
        release_tx.send(()).unwrap();
        assert_eq!(recorder.join().unwrap(), Some(()));
        assert!(ack_rx.recv().unwrap());
        owner.join().unwrap();
        assert_eq!(
            with_capture_barrier(host, pane, |capture| capture),
            Some(false)
        );
    }

    #[test]
    fn barrier_allows_private_delivery_without_creating_recording_copy() {
        let host = crate::runtime::PaneRuntimeHost::detached();
        let host = &host;
        let pane = crate::ids::new_uuid();
        assert!(suppress(host, pane));
        let mut delivered = false;
        let mut copied = false;
        assert_eq!(
            with_capture_barrier(host, pane, |capture| {
                delivered = true;
                if capture {
                    copied = true;
                }
                7
            }),
            Some(7)
        );
        assert!(delivered);
        assert!(!copied);
    }

    #[test]
    fn producers_require_exact_membership_identity_nonce_and_generation() {
        let host = crate::runtime::PaneRuntimeHost::detached();
        let host = &host;
        let pane = crate::ids::new_uuid();
        let a = crate::ids::new_uuid();
        let b = crate::ids::new_uuid();
        let nonce = crate::ids::new_uuid();
        register_producer(host, pane, a).unwrap();
        register_producer(host, pane, b).unwrap();
        let generation = begin_barrier(host, pane, nonce, true).unwrap();
        assert!(with_producer_admission(host, pane, a, || ()).is_none());
        assert!(!acknowledge_producer(
            host,
            pane,
            nonce,
            generation,
            crate::ids::new_uuid(),
            true
        ));
        assert!(!acknowledge_producer(
            host,
            pane,
            nonce,
            generation + 1,
            a,
            true
        ));
        assert!(!acknowledge_producer(
            host,
            pane,
            crate::ids::new_uuid(),
            generation,
            a,
            true
        ));
        assert!(acknowledge_producer(host, pane, nonce, generation, a, true));
        assert!(!finish_barrier(host, pane, nonce, generation)); // lost peer acknowledgment
        assert!(acknowledge_producer(host, pane, nonce, generation, b, true));
        assert!(barrier_ready(host, pane, nonce, generation));
        assert!(finish_barrier(host, pane, nonce, generation));
        assert!(!finish_barrier(host, pane, nonce, generation));
        assert_eq!(
            with_capture_barrier(host, pane, |capture| capture),
            Some(false)
        );
        assert!(register_producer(host, pane, crate::ids::new_uuid()).is_err());
        assert!(!suppress(host, pane)); // legacy suppression cannot be restored by v2
        let exit = begin_barrier(host, pane, nonce, false).unwrap();
        assert!(!barrier_ready(host, pane, nonce, generation));
        assert!(acknowledge_producer(host, pane, nonce, exit, a, true));
        assert!(acknowledge_producer(host, pane, nonce, exit, b, true));
        assert!(finish_barrier(host, pane, nonce, exit));
        assert_eq!(
            with_capture_barrier(host, pane, |capture| capture),
            Some(true)
        );
    }

    #[test]
    fn unsupported_or_changed_producers_cannot_release_suppression() {
        let host = crate::runtime::PaneRuntimeHost::detached();
        let host = &host;
        for changed in [false, true] {
            let pane = crate::ids::new_uuid();
            let client = crate::ids::new_uuid();
            let nonce = crate::ids::new_uuid();
            register_producer(host, pane, client).unwrap();
            let generation = begin_barrier(host, pane, nonce, true).unwrap();
            if changed {
                register_producer(host, pane, crate::ids::new_uuid()).unwrap();
            }
            acknowledge_producer(host, pane, nonce, generation, client, changed);
            assert!(!finish_barrier(host, pane, nonce, generation));
            assert_eq!(
                with_capture_barrier(host, pane, |capture| capture),
                Some(false)
            );
            assert!(with_producer_admission(host, pane, client, || ()).is_none());
        }
    }

    #[test]
    fn refused_and_failed_barriers_leave_input_open_and_recording_suppressed() {
        let host = crate::runtime::PaneRuntimeHost::detached();
        let host = &host;
        let pane = crate::ids::new_uuid();
        let client = crate::ids::new_uuid();
        let nonce = crate::ids::new_uuid();
        // No producers: refused before anything is blocked.
        register_producer(host, pane, client).unwrap();
        unregister_producer(host, client);
        assert!(begin_barrier(host, pane, nonce, true).is_none());
        register_producer(host, pane, client).unwrap();
        assert!(with_producer_admission(host, pane, client, || ()).is_some());
        assert_eq!(
            with_capture_barrier(host, pane, |capture| capture),
            Some(true)
        );
        // A barrier no producer acknowledged aborts: input reopens, recording
        // stays suppressed.
        let generation = begin_barrier(host, pane, nonce, true).unwrap();
        assert!(with_producer_admission(host, pane, client, || ()).is_none());
        abort_barrier(host, pane, nonce, generation);
        assert!(with_producer_admission(host, pane, client, || ()).is_some());
        assert_eq!(
            with_capture_barrier(host, pane, |capture| capture),
            Some(false)
        );
        // A stale abort changes nothing.
        abort_barrier(host, pane, nonce, generation);
        assert!(with_producer_admission(host, pane, client, || ()).is_some());
    }

    #[test]
    fn closed_panes_leave_the_producer_table() {
        let host = crate::runtime::PaneRuntimeHost::detached();
        let host = &host;
        let pane = crate::ids::new_uuid();
        let client = crate::ids::new_uuid();
        register_producer(host, pane, client).unwrap();
        begin_barrier(host, pane, crate::ids::new_uuid(), true).unwrap();
        forget_pane(host, pane);
        assert!(host.private_input().producers.lock().unwrap().is_empty());
    }

    #[test]
    fn acknowledged_suppression_prevents_all_future_recording_copies() {
        let host = crate::runtime::PaneRuntimeHost::detached();
        let host = &host;
        let pane = crate::ids::new_uuid();
        assert_eq!(while_capture_allowed(host, pane, || 1), Some(1));
        assert!(suppress(host, pane));
        assert_eq!(
            while_capture_allowed(host, pane, || panic!("must not copy private input")),
            None::<()>
        );
        assert!(suppress(host, pane));
        assert_eq!(while_capture_allowed(host, pane, || 1), None);
    }

    /// A pane whose private interval `client` alone acknowledged.
    fn enter(host: &crate::runtime::PaneRuntimeHost, pane: Uuid, client: Uuid, nonce: Uuid) {
        let generation = begin_barrier(host, pane, nonce, true).unwrap();
        assert!(acknowledge_producer(
            host, pane, nonce, generation, client, true
        ));
        assert!(finish_barrier(host, pane, nonce, generation));
    }

    fn recorded(host: &crate::runtime::PaneRuntimeHost, pane: Uuid) -> bool {
        while_capture_allowed(host, pane, || ()).is_some()
    }

    /// A request one client did not answer does not refuse every later one:
    /// the next needs every acknowledgment anew, and recording never resumes.
    #[test]
    fn a_failed_request_may_be_tried_again_without_ever_recording() {
        let host = crate::runtime::PaneRuntimeHost::detached();
        let host = &host;
        let pane = crate::ids::new_uuid();
        let (client, stuck) = (crate::ids::new_uuid(), crate::ids::new_uuid());
        register_producers(host, &[pane], client).unwrap();
        register_producers(host, &[pane], stuck).unwrap();
        let first = crate::ids::new_uuid();
        let failed = begin_barrier(host, pane, first, true).unwrap();
        assert!(acknowledge_producer(
            host, pane, first, failed, client, true
        ));
        assert_eq!(
            barrier_progress(host, pane, first, failed),
            BarrierProgress::Waiting(1)
        );
        abort_barrier(host, pane, first, failed);

        // The stuck client is still there: its late answer to the first
        // request counts for nothing in the second.
        let second = crate::ids::new_uuid();
        let retry = begin_barrier(host, pane, second, true).unwrap();
        assert!(!acknowledge_producer(
            host, pane, first, failed, stuck, true
        ));
        assert!(!acknowledge_producer(
            host, pane, second, failed, stuck, true
        ));
        assert!(acknowledge_producer(
            host, pane, second, retry, client, true
        ));
        assert!(!finish_barrier(host, pane, second, retry));
        assert!(!recorded(host, pane));
        assert!(acknowledge_producer(host, pane, second, retry, stuck, true));
        assert!(finish_barrier(host, pane, second, retry));
        assert_eq!(
            register_producer(host, pane, crate::ids::new_uuid()),
            Err(ProducerRefusal::PrivateInterval)
        );

        let exit = begin_barrier(host, pane, second, false).unwrap();
        assert!(acknowledge_producer(host, pane, second, exit, client, true));
        assert!(acknowledge_producer(host, pane, second, exit, stuck, true));
        assert!(finish_barrier(host, pane, second, exit));
        assert!(!recorded(host, pane), "what failed closed stays closed");
        register_producer(host, pane, crate::ids::new_uuid()).unwrap();
    }

    /// A producer that refuses, joins or leaves settles a barrier at once.
    #[test]
    fn a_barrier_that_cannot_succeed_is_denied_without_waiting() {
        type Change = fn(&crate::runtime::PaneRuntimeHost, Uuid, Uuid, Uuid, u64);
        let host = crate::runtime::PaneRuntimeHost::detached();
        let host = &host;
        let changes: [Change; 4] = [
            |host, pane, client, nonce, generation| {
                acknowledge_producer(host, pane, nonce, generation, client, false);
            },
            |host, pane, _, _, _| {
                register_producer(host, pane, crate::ids::new_uuid()).unwrap();
            },
            |host, _, client, _, _| unregister_producer(host, client),
            |host, pane, _, _, _| forget_pane(host, pane),
        ];
        for change in changes {
            let pane = crate::ids::new_uuid();
            let client = crate::ids::new_uuid();
            let nonce = crate::ids::new_uuid();
            register_producer(host, pane, client).unwrap();
            let generation = begin_barrier(host, pane, nonce, true).unwrap();
            assert_eq!(
                barrier_progress(host, pane, nonce, generation),
                BarrierProgress::Waiting(1)
            );
            change(host, pane, client, nonce, generation);
            assert_eq!(
                barrier_progress(host, pane, nonce, generation),
                BarrierProgress::Denied
            );
        }
    }

    /// A legacy suppression stays absorbing, whatever a v2 request left.
    #[test]
    fn legacy_suppression_after_a_failed_request_refuses_v2_for_good() {
        let host = crate::runtime::PaneRuntimeHost::detached();
        let host = &host;
        let pane = crate::ids::new_uuid();
        let client = crate::ids::new_uuid();
        let nonce = crate::ids::new_uuid();
        register_producer(host, pane, client).unwrap();
        enter(host, pane, client, nonce);
        unregister_producer(host, client);
        register_producer(host, pane, client).unwrap();
        assert!(suppress(host, pane));
        assert!(begin_barrier(host, pane, nonce, false).is_none());
        assert!(begin_barrier(host, pane, crate::ids::new_uuid(), true).is_none());
        assert!(!recorded(host, pane));
    }

    /// The only client of a private interval reconnects with a new identity:
    /// it is admitted, and the program's exit is still answered.
    #[test]
    fn an_interval_ends_with_its_last_producer_and_recording_stays_off() {
        let host = crate::runtime::PaneRuntimeHost::detached();
        let host = &host;
        let pane = crate::ids::new_uuid();
        let (client, other) = (crate::ids::new_uuid(), crate::ids::new_uuid());
        let nonce = crate::ids::new_uuid();
        register_producer(host, pane, client).unwrap();
        register_producer(host, pane, other).unwrap();
        let generation = begin_barrier(host, pane, nonce, true).unwrap();
        assert!(acknowledge_producer(
            host, pane, nonce, generation, client, true
        ));
        assert!(acknowledge_producer(
            host, pane, nonce, generation, other, true
        ));
        assert!(finish_barrier(host, pane, nonce, generation));
        let again = crate::ids::new_uuid();
        unregister_producer(host, other);
        assert_eq!(
            register_producer(host, pane, again),
            Err(ProducerRefusal::PrivateInterval),
            "a producer is left"
        );
        // Leaving another session's panes leaves this one's alone.
        retain_producer(host, client, &BTreeSet::from([pane]));
        assert!(register_producer(host, pane, again).is_err());

        unregister_producer(host, client);
        register_producer(host, pane, again).unwrap();
        assert!(with_producer_admission(host, pane, again, || ()).is_some());
        assert!(!recorded(host, pane));
        let exit = begin_barrier(host, pane, nonce, false).unwrap();
        assert!(acknowledge_producer(host, pane, nonce, exit, again, true));
        assert!(finish_barrier(host, pane, nonce, exit));
        assert!(!recorded(host, pane));
        assert!(begin_barrier(host, pane, nonce, false).is_none());
    }
}
