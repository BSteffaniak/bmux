//! Pane output pushed to attach clients (see `docs/development/pane-output-performance.md`).
//!
//! A client that subscribes stops reading its pane output with `attach-pane-output-batch`. When a
//! subscribed pane has new output, its reader wakes the client's subscription through the wire
//! sink; once the server can send that client a message it pulls from this source, which reads
//! everything the client has not seen for its panes, as one batch. A client that falls behind is
//! not queued messages: its output collects in the pane's buffer and is read later, together, or
//! reported as a gap past the buffer's retention (the client then resynchronizes from a snapshot).
//!
//! Frames are pushed the same way (`subscribe_frames`): a subscribed client is sent, when it can
//! take a message, frames bringing its replicas of its panes level with their grids. Frames are
//! built when sent, from the grids as they then are, so a client that falls behind is sent one
//! frame a pane, never a backlog.
//!
//! A client may have its frame pushes paced (`subscribe_paced_frames`): it is sent at most a small
//! window of pushes it has not reported applied ([`FramePacing`]). "Can take a message" only means
//! the transport took the previous one, and a route holds megabytes (stream windows, resume
//! buffers, relay sockets) while a client reads eagerly, so without pacing a client behind a slow
//! route is sent frames faster than it applies them and everything else it receives (replies its
//! input waits on) queues behind them. Paced, a client that falls behind is sent nothing until it
//! reports a push applied, and then frames built from the grids as they are then.
//!
//! Paced pushes also keep a small gap while output keeps coming ([`PushSpacing`]). It is counted from the last push sent, so it never adds to a wait for
//! window: behind a slow route the reports are further apart than the gap.
//!
//! The same mechanism tells a client that its input producer barriers changed, so it reads them
//! when they do instead of polling.

use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::Duration;
use switchy_thread::sync::MutexGuard;
use switchy_thread::sync::{Arc, Mutex, PoisonError};

use bmux_pane_runtime_plugin_api::attach_runtime_state::AttachPaneOutputBatch;
use bmux_plugin_sdk::WireEventSink;
use bmux_session_models::{ClientId, SessionId};
use switchy_uuid::Uuid;

use bmux_pane_runtime_plugin_api::attach_paced_frames_v1::PacedFrames;
use bmux_pane_runtime_plugin_api::{
    FRAME_PUSH_KIND, OUTPUT_PUSH_KIND, PACED_FRAME_PUSH_KIND, PRODUCER_BARRIERS_CHANGED_KIND,
};
use switchy_thread::sync::atomic::{AtomicU64, Ordering};
use switchy_time::Instant;

use super::push_spacing::PushSpacing;

struct Subscription {
    session_id: Uuid,
    pane_ids: Vec<Uuid>,
    max_bytes: usize,
}

/// A client's pushed frames: its panes (session, pane), the history a reset frame carries at
/// most, whether it observes them (need not be attached to their sessions), and, when the client
/// paces them, how many pushes it may still be sent.
struct FrameSubscription {
    targets: Vec<(Uuid, Uuid)>,
    max_history_lines: usize,
    observer: bool,
    pacing: Option<FramePacing>,
    /// How far apart its paced pushes are (unpaced ones are not spaced).
    spacing: PushSpacing,
    /// The client has frames waiting it has no window for: the host was told it holds data
    /// back for the client (see [`report_held_back`]).
    held_back: bool,
}

/// Flow control of one paced frame subscription (a stream): pushes are numbered from 1, and at
/// most `window` may be sent that the client has not reported applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FramePacing {
    stream: u64,
    window: u64,
    sent: u64,
    applied: u64,
}

/// A client reported applied a push it was never sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OverAcknowledged {
    pub sequence: u64,
    pub sent: u64,
}

impl FramePacing {
    /// The largest window a client may ask for: more only buffers frames in the route.
    pub(crate) const MAX_WINDOW: u32 = 8;

    /// A new stream with the whole window (asked, kept within 1..=[`Self::MAX_WINDOW`]) free.
    pub(crate) fn new(stream: u64, window: u32) -> Self {
        Self {
            stream,
            window: u64::from(window.clamp(1, Self::MAX_WINDOW)),
            sent: 0,
            applied: 0,
        }
    }

    pub(crate) const fn stream(&self) -> u64 {
        self.stream
    }

    /// The window in use.
    pub(crate) fn window(&self) -> u32 {
        u32::try_from(self.window).unwrap_or(Self::MAX_WINDOW)
    }

    /// Number of pushes currently sent and not yet reported applied.
    pub(crate) const fn in_flight(&self) -> u64 {
        self.sent.saturating_sub(self.applied)
    }

    /// Number of pushes that may still be sent before waiting for an acknowledgement.
    pub(crate) const fn remaining_credits(&self) -> u64 {
        self.window.saturating_sub(self.in_flight())
    }

    /// Whether another push may be sent now.
    pub(crate) const fn has_credit(&self) -> bool {
        self.remaining_credits() > 0
    }

    /// Whether the final pacing credit should be reserved for focused-pane updates.
    ///
    /// Reserved only when `window > 1` and exactly 1 credit remains (meaning at
    /// least one push is already in flight and its acknowledgement will restore
    /// credits for unfocused panes). When `window == 1`, no push is in flight at
    /// `remaining_credits() == 1`, so reserving would starve unfocused panes.
    pub(crate) const fn should_reserve_last_credit_for_focused(&self) -> bool {
        self.window > 1 && self.remaining_credits() == 1
    }

    /// Count a push sent; returns its sequence.
    pub(crate) const fn send(&mut self) -> u64 {
        self.sent += 1;
        self.sent
    }

    /// The client applied the pushes of `stream` through `sequence`. Returns whether that freed
    /// window (a report of another stream, or of pushes already reported, frees none).
    pub(crate) fn applied(&mut self, stream: u64, sequence: u64) -> Result<bool, OverAcknowledged> {
        if stream != self.stream {
            return Ok(false);
        }
        if sequence > self.sent {
            return Err(OverAcknowledged {
                sequence,
                sent: self.sent,
            });
        }
        if sequence <= self.applied {
            return Ok(false);
        }
        self.applied = sequence;
        Ok(true)
    }
}

/// One pane-runtime activation's push subscriptions, pending barrier
/// notices and pull-source registration. Owned by that activation's host
/// handles; nothing here is process-wide.
#[derive(Default)]
pub(crate) struct OutputPushState {
    subscriptions: Mutex<BTreeMap<Uuid, Subscription>>,
    frame_subscriptions: Mutex<BTreeMap<Uuid, FrameSubscription>>,
    barriers_changed: Mutex<std::collections::BTreeSet<Uuid>>,
    /// Cached `session_id -> focused_pane_id` updated by focus publications so
    /// push batching can prioritize the focused pane without snapshotting the
    /// full session layout on every frame.
    focused_panes: Mutex<BTreeMap<Uuid, Uuid>>,
    /// The last paced stream started (streams are numbered from 1).
    last_paced_stream: AtomicU64,
    registered: OnceLock<bool>,
}

fn subscriptions(
    host: &crate::runtime::PaneRuntimeHost,
) -> MutexGuard<'_, BTreeMap<Uuid, Subscription>> {
    host.output_push()
        .subscriptions
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn frame_subscriptions(
    host: &crate::runtime::PaneRuntimeHost,
) -> MutexGuard<'_, BTreeMap<Uuid, FrameSubscription>> {
    host.output_push()
        .frame_subscriptions
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn sink(host: &crate::runtime::PaneRuntimeHost) -> Option<Arc<dyn WireEventSink>> {
    host.wire_sink()
}

fn barriers_changed(
    host: &crate::runtime::PaneRuntimeHost,
) -> MutexGuard<'_, std::collections::BTreeSet<Uuid>> {
    host.output_push()
        .barriers_changed
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn focused_panes(host: &crate::runtime::PaneRuntimeHost) -> MutexGuard<'_, BTreeMap<Uuid, Uuid>> {
    host.output_push()
        .focused_panes
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Update the cached per-session focused pane map used to prioritize pushed frames.
pub(crate) fn update_focused_panes(
    host: &crate::runtime::PaneRuntimeHost,
    focused: BTreeMap<Uuid, Uuid>,
) {
    *focused_panes(host) = focused;
}

/// Look up the currently focused pane for `session_id` from the focus cache,
/// falling back to the registered runtime on a cache miss.
fn focused_pane_for_session(
    host: &crate::runtime::PaneRuntimeHost,
    handle: &bmux_pane_runtime_state::SessionRuntimeManagerHandle,
    session_id: Uuid,
) -> Option<Uuid> {
    if let Some(focused) = focused_panes(host).get(&session_id).copied() {
        return Some(focused);
    }
    let focused = handle
        .0
        .snapshot_session_runtime(SessionId(session_id))
        .map(|snapshot| snapshot.focused_pane_id);
    if let Some(focused_id) = focused {
        focused_panes(host).insert(session_id, focused_id);
    }
    focused
}

/// Move `focused_pane` to index 0 of `pane_ids`, preserving the relative order
/// of all remaining panes.
fn prioritize_focused_pane(pane_ids: &mut [Uuid], focused_pane: Option<Uuid>) {
    if let Some(focused) = focused_pane
        && let Some(pos) = pane_ids.iter().position(|pane_id| *pane_id == focused)
        && pos > 0
    {
        pane_ids[..=pos].rotate_right(1);
    }
}

/// Order `pane_ids` with `focused_pane` first, and when `reserve_for_focused`
/// is true and multiple panes are subscribed alongside a known focused pane,
/// narrow the batch to only `[focused_pane]` so unfocused floods cannot burn
/// the final pacing credit. Returns `(selected_pane_ids, reserved_for_focused)`.
fn select_paced_pane_ids(
    pane_ids: &[Uuid],
    focused_pane: Option<Uuid>,
    reserve_for_focused: bool,
) -> (Vec<Uuid>, bool) {
    let mut ordered = pane_ids.to_vec();
    prioritize_focused_pane(&mut ordered, focused_pane);
    if reserve_for_focused
        && ordered.len() > 1
        && let Some(focused) = focused_pane
        && ordered.first() == Some(&focused)
    {
        ordered.truncate(1);
        return (ordered, true);
    }
    (ordered, false)
}

/// Register the pull sources with the host once. False when the host cannot push.
fn source_registered(host: &crate::runtime::PaneRuntimeHost) -> bool {
    *host.output_push().registered.get_or_init(|| {
        sink(host).is_some_and(|sink| {
            let output_host = host.clone();
            let frame_host = host.clone();
            let paced_host = host.clone();
            let barrier_host = host.clone();
            sink.register_pull_source(
                OUTPUT_PUSH_KIND.to_string(),
                Arc::new(move |client| pull(&output_host, client)),
            )
            .is_ok()
                && sink
                    .register_pull_source(
                        FRAME_PUSH_KIND.to_string(),
                        Arc::new(move |client| pull_frames(&frame_host, client)),
                    )
                    .is_ok()
                && sink
                    .register_pull_source(
                        PACED_FRAME_PUSH_KIND.to_string(),
                        Arc::new(move |client| pull_paced_frames(&paced_host, client)),
                    )
                    .is_ok()
                && sink
                    .register_pull_source(
                        PRODUCER_BARRIERS_CHANGED_KIND.to_string(),
                        Arc::new(move |client| pull_barriers_changed(&barrier_host, client)),
                    )
                    .is_ok()
        })
    })
}

/// Input producer barriers of these clients began or settled: tell them.
pub fn producer_barriers_changed(
    host: &crate::runtime::PaneRuntimeHost,
    clients: impl IntoIterator<Item = Uuid>,
) {
    if !source_registered(host) {
        return;
    }
    let Some(sink) = sink(host) else {
        return;
    };
    for client in clients {
        barriers_changed(host).insert(client);
        if sink.wake(client).is_err() {
            barriers_changed(host).remove(&client);
        }
    }
}

fn pull_barriers_changed(host: &crate::runtime::PaneRuntimeHost, client: Uuid) -> Option<Vec<u8>> {
    barriers_changed(host).remove(&client).then(Vec::new)
}

/// Push `client`'s output for `pane_ids` in `session_id` (replacing any earlier set; empty
/// stops). Returns whether output is now pushed.
pub fn subscribe(
    host: &crate::runtime::PaneRuntimeHost,
    client: Uuid,
    session_id: Uuid,
    pane_ids: Vec<Uuid>,
    max_bytes: usize,
) -> bool {
    if pane_ids.is_empty() {
        subscriptions(host).remove(&client);
        return false;
    }
    if !source_registered(host) {
        return false;
    }
    subscriptions(host).insert(
        client,
        Subscription {
            session_id,
            pane_ids,
            max_bytes,
        },
    );
    // Output that arrived before the subscription is sent now.
    wake(host, client)
}

/// Push frames of `pane_ids` in `session_id` to `client` (replacing any earlier set; empty
/// stops). Returns whether frames are now pushed.
pub fn subscribe_frames(
    host: &crate::runtime::PaneRuntimeHost,
    client: Uuid,
    session_id: Uuid,
    pane_ids: Vec<Uuid>,
    max_history_lines: usize,
) -> bool {
    if pane_ids.is_empty() {
        replace_frame_subscription(host, client, None);
        return false;
    }
    if !source_registered(host) {
        return false;
    }
    replace_frame_subscription(
        host,
        client,
        Some(FrameSubscription {
            targets: pane_ids
                .into_iter()
                .map(|pane_id| (session_id, pane_id))
                .collect(),
            max_history_lines,
            observer: false,
            pacing: None,
            spacing: PushSpacing::default(),
            held_back: false,
        }),
    );
    // The panes as they are now are sent at once.
    wake(host, client)
}

/// Push frames of `pane_ids` in `session_id` to `client`, paced by it: as [`subscribe_frames`],
/// but with at most `window` pushes outstanding (see [`FramePacing`]). Each call starts a new
/// stream with the whole window free, so a client that lost track of its pushes (it resubscribes
/// whenever it starts its replicas over or changes panes) is never left without window. Returns
/// the new stream's pacing, or `None` when frames are not pushed (empty `pane_ids` stops).
pub fn subscribe_paced_frames(
    host: &crate::runtime::PaneRuntimeHost,
    client: Uuid,
    session_id: Uuid,
    pane_ids: Vec<Uuid>,
    max_history_lines: usize,
    window: u32,
) -> Option<FramePacing> {
    if pane_ids.is_empty() {
        replace_frame_subscription(host, client, None);
        return None;
    }
    if !source_registered(host) {
        return None;
    }
    let stream = host
        .output_push()
        .last_paced_stream
        .fetch_add(1, Ordering::Relaxed)
        + 1;
    let pacing = FramePacing::new(stream, window);
    replace_frame_subscription(
        host,
        client,
        Some(FrameSubscription {
            targets: pane_ids
                .into_iter()
                .map(|pane_id| (session_id, pane_id))
                .collect(),
            max_history_lines,
            observer: false,
            pacing: Some(pacing),
            spacing: PushSpacing::default(),
            held_back: false,
        }),
    );
    // The panes as they are now are sent at once.
    wake(host, client).then_some(pacing)
}

/// `client` applied its paced pushes of `stream` through `sequence`: send it more if that freed
/// window. Reports of an earlier stream (or of a client no longer paced) change nothing.
pub fn paced_frames_applied(
    host: &crate::runtime::PaneRuntimeHost,
    client: Uuid,
    stream: u64,
    sequence: u64,
) -> Result<(), OverAcknowledged> {
    let freed = frame_subscriptions(host)
        .get_mut(&client)
        .and_then(|subscription| subscription.pacing.as_mut())
        .map_or(Ok(false), |pacing| pacing.applied(stream, sequence))?;
    if freed {
        // Frames for what changed while it had no window are built now.
        wake(host, client);
    }
    Ok(())
}

/// `client`'s replicas were started over: if its frames are pushed, push the reset frames now
/// (its panes may have no new output to wake it).
pub fn frames_reset(host: &crate::runtime::PaneRuntimeHost, client: Uuid) {
    let pushed = frame_subscriptions(host)
        .get_mut(&client)
        .map(|subscription| subscription.spacing.end())
        .is_some();
    if pushed {
        wake(host, client);
    }
}

/// `client` sent input (keys, a paste, the mouse, a new size, a pane command): its next push
/// goes at once, also one that waits for its gap now, and those after it follow closer.
pub fn client_input(host: &crate::runtime::PaneRuntimeHost, client: Uuid) {
    let waiting = frame_subscriptions(host)
        .get_mut(&client)
        .is_some_and(|subscription| subscription.spacing.input(Instant::now()));
    if waiting {
        wake(host, client);
    }
}

/// Wake `client` when the gap its next push waits for ends, in `wait`. Returns whether it will be;
/// off the host runtime nothing can wait.
fn wake_after(host: &crate::runtime::PaneRuntimeHost, client: Uuid, wait: Duration) -> bool {
    let Some(runtime) = bmux_plugin_sdk::rt::RuntimeContext::capture() else {
        return false;
    };
    let host = host.clone();
    drop(crate::runtime::spawn_on(&runtime, async move {
        bmux_plugin_sdk::rt::time::sleep(wait).await;
        let subscribed = frame_subscriptions(&host)
            .get_mut(&client)
            .map(|subscription| subscription.spacing.woken())
            .is_some();
        if subscribed {
            wake(&host, client);
        }
    }));
    true
}

/// `client` disconnected: forget everything pushed to it.
pub fn forget_client(host: &crate::runtime::PaneRuntimeHost, client: Uuid) {
    subscriptions(host).remove(&client);
    frame_subscriptions(host).remove(&client);
    barriers_changed(host).remove(&client);
}

/// Push `client` frames of `targets` (session, pane) as an observer, authorized by the caller;
/// empty `targets` stops it.
pub fn observe_frames(
    host: &crate::runtime::PaneRuntimeHost,
    client: Uuid,
    targets: Vec<(Uuid, Uuid)>,
    max_history_lines: usize,
) -> bool {
    if targets.is_empty() {
        replace_frame_subscription(host, client, None);
        return false;
    }
    if !source_registered(host) {
        return false;
    }
    replace_frame_subscription(
        host,
        client,
        Some(FrameSubscription {
            targets,
            max_history_lines,
            observer: true,
            pacing: None,
            spacing: PushSpacing::default(),
            held_back: false,
        }),
    );
    wake(host, client)
}

/// Set (or, with `None`, remove) `client`'s frame subscription. A replaced subscription that held
/// data back for the client holds none any more.
fn replace_frame_subscription(
    host: &crate::runtime::PaneRuntimeHost,
    client: Uuid,
    subscription: Option<FrameSubscription>,
) {
    let previous = match subscription {
        Some(subscription) => frame_subscriptions(host).insert(client, subscription),
        None => frame_subscriptions(host).remove(&client),
    };
    if previous.is_some_and(|previous| previous.held_back) {
        report_held_back(host, client, false);
    }
}

/// Tell the host whether paced frames are held back for `client` (it has frames waiting and no
/// window for them), so the transport carrying them counts the route as under demand.
fn report_held_back(host: &crate::runtime::PaneRuntimeHost, client: Uuid, held: bool) {
    if let Some(sink) = sink(host) {
        // A hint: a disconnected client is forgotten anyway.
        let _ = sink.hold_back(client, PACED_FRAME_PUSH_KIND, held);
    }
}

/// `client` has paced frames waiting that its window does not let through: mark it held back,
/// telling the host when it was not already.
fn note_held_back(host: &crate::runtime::PaneRuntimeHost, client: Uuid) {
    let report = frame_subscriptions(host)
        .get_mut(&client)
        .is_some_and(|subscription| !std::mem::replace(&mut subscription.held_back, true));
    if report {
        report_held_back(host, client, true);
    }
}

fn wake(host: &crate::runtime::PaneRuntimeHost, client: Uuid) -> bool {
    let woken = sink(host).is_some_and(|sink| sink.wake(client).is_ok());
    if !woken {
        // Disconnected (or no host): stop pushing to it.
        subscriptions(host).remove(&client);
        frame_subscriptions(host).remove(&client);
    }
    woken
}

/// A pane has new output: wake the clients that have it pushed.
pub fn pane_output_available(
    host: &crate::runtime::PaneRuntimeHost,
    session_id: Uuid,
    pane_id: Uuid,
) {
    // A client's scene may show another session's pane (content a plugin
    // embeds); pane ids are unique, so the pane alone names its readers.
    let mut clients: Vec<Uuid> = subscriptions(host)
        .iter()
        .filter(|(_, subscription)| subscription.pane_ids.contains(&pane_id))
        .map(|(client, _)| *client)
        .collect();
    clients.extend(
        frame_subscriptions(host)
            .iter()
            .filter(|(_, subscription)| {
                if subscription.observer {
                    subscription.targets.contains(&(session_id, pane_id))
                } else {
                    subscription
                        .targets
                        .iter()
                        .any(|(_, pane)| *pane == pane_id)
                }
            })
            .map(|(client, _)| *client),
    );
    clients.sort_unstable();
    clients.dedup();
    for client in clients {
        wake(host, client);
    }
}

/// The host can send to `client`: everything it has not seen for its panes, encoded.
fn pull(host: &crate::runtime::PaneRuntimeHost, client: Uuid) -> Option<Vec<u8>> {
    let (session_id, mut pane_ids, max_bytes) = {
        let subscriptions = subscriptions(host);
        let subscription = subscriptions.get(&client)?;
        (
            subscription.session_id,
            subscription.pane_ids.clone(),
            subscription.max_bytes,
        )
    };
    let handle = host.registered_session_runtime()?;
    let focused_pane = focused_pane_for_session(host, &handle, session_id);
    prioritize_focused_pane(&mut pane_ids, focused_pane);
    let (chunks, still_pending) = handle.0.attach_pane_output_batch_with_dirty_check(
        SessionId(session_id),
        ClientId(client),
        &pane_ids,
        max_bytes,
        bmux_pane_runtime_state::OutputReader::Push,
    );
    let Ok(chunks) = chunks else {
        // Detached from the session: stop pushing.
        subscriptions(host).remove(&client);
        return None;
    };
    if still_pending {
        // More than one message's worth: read the rest once this one is queued.
        wake(host, client);
    }
    if chunks.is_empty() {
        return None;
    }
    let batch = AttachPaneOutputBatch {
        chunks: chunks
            .into_iter()
            .map(super::attach_state::chunk_to_record)
            .collect(),
        output_still_pending: still_pending,
    };
    bmux_ipc::encode(&batch).ok()
}

/// The host can send to `client`: frames for its panes that changed, encoded (an unpaced
/// subscription).
fn pull_frames(host: &crate::runtime::PaneRuntimeHost, client: Uuid) -> Option<Vec<u8>> {
    let (frames, still_pending) = build_frames(host, client, false)?;
    bmux_ipc::encode(&super::attach_state::frames_record(frames, still_pending)).ok()
}

/// The host can send to `client`: frames for its panes that changed, encoded as the next push of
/// its paced stream, if it has window for one.
fn pull_paced_frames(host: &crate::runtime::PaneRuntimeHost, client: Uuid) -> Option<Vec<u8>> {
    bmux_ipc::encode(&next_paced_push(host, client, || {
        build_frames(host, client, true)
    })?)
    .ok()
}

/// `client`'s next paced push of the frames `build` makes, unless its gap has yet to end.
fn next_paced_push(
    host: &crate::runtime::PaneRuntimeHost,
    client: Uuid,
    build: impl FnOnce() -> Option<(Vec<bmux_pane_runtime_state::AttachPaneFrame>, bool)>,
) -> Option<PacedFrames> {
    if waits_for_gap(host, client) {
        return None;
    }
    let (frames, still_pending) = build()?;
    let (stream, sequence) = count_paced_push(host, client);
    Some(PacedFrames {
        stream,
        sequence,
        frames: super::attach_state::frames_record(frames, still_pending),
    })
}

/// Whether `client`'s next paced push has to wait for its gap to end; it is woken then.
fn waits_for_gap(host: &crate::runtime::PaneRuntimeHost, client: Uuid) -> bool {
    let mut subscriptions = frame_subscriptions(host);
    let Some(subscription) = subscriptions.get_mut(&client) else {
        return false;
    };
    // Without window it is the client's report that wakes it (see `build_frames_with`).
    let Some(pacing) = subscription.pacing.filter(FramePacing::has_credit) else {
        return false;
    };
    let Some(wait) = subscription
        .spacing
        .wait(Instant::now(), pacing.in_flight())
    else {
        return false;
    };
    if !subscription.spacing.start_waking() || wake_after(host, client, wait) {
        return true;
    }
    subscription.spacing.woken();
    false
}

/// Count a paced push to `client`: its stream and sequence. Frames already built are sent even
/// if the subscription changed meanwhile (the client's replicas expect them): they count against
/// the stream now subscribed, or are sent outside any (stream 0) if the client is no longer paced.
fn count_paced_push(host: &crate::runtime::PaneRuntimeHost, client: Uuid) -> (u64, u64) {
    frame_subscriptions(host)
        .get_mut(&client)
        .and_then(|subscription| {
            let pacing = subscription.pacing.as_mut()?;
            subscription.spacing.sent(Instant::now());
            Some((pacing.stream(), pacing.send()))
        })
        .unwrap_or((0, 0))
}

/// Frames for `client`'s panes that changed, and whether more are pending, for a subscription
/// that is `paced` (and has window) or not as asked.
fn build_frames(
    host: &crate::runtime::PaneRuntimeHost,
    client: Uuid,
    paced: bool,
) -> Option<(Vec<bmux_pane_runtime_state::AttachPaneFrame>, bool)> {
    build_frames_with(
        host,
        client,
        paced,
        || host.registered_session_runtime(),
        |handle, session_id| focused_pane_for_session(host, handle, session_id),
        |handle, targets, max_history_lines| {
            handle
                .0
                .observe_pane_frames(ClientId(client), targets, max_history_lines)
        },
        |handle, session_id, pane_ids, max_history_lines| {
            handle.0.attach_pane_frames(
                SessionId(session_id),
                ClientId(client),
                pane_ids,
                max_history_lines,
                bmux_pane_runtime_state::OutputReader::Push,
            )
        },
    )
}

fn build_frames_with<H, GetHandle, ResolveFocused, FetchObserved, FetchAttached>(
    host: &crate::runtime::PaneRuntimeHost,
    client: Uuid,
    paced: bool,
    get_handle: GetHandle,
    resolve_focused: ResolveFocused,
    fetch_observed: FetchObserved,
    fetch_attached: FetchAttached,
) -> Option<(Vec<bmux_pane_runtime_state::AttachPaneFrame>, bool)>
where
    GetHandle: FnOnce() -> Option<H>,
    ResolveFocused: Fn(&H, Uuid) -> Option<Uuid>,
    FetchObserved: FnOnce(
        &H,
        &[(SessionId, Uuid)],
        usize,
    ) -> Result<
        (Vec<bmux_pane_runtime_state::AttachPaneFrame>, bool),
        bmux_pane_runtime_state::SessionRuntimeError,
    >,
    FetchAttached: FnOnce(
        &H,
        Uuid,
        &[Uuid],
        usize,
    ) -> Result<
        (Vec<bmux_pane_runtime_state::AttachPaneFrame>, bool),
        bmux_pane_runtime_state::SessionRuntimeError,
    >,
{
    let (targets, max_history_lines, observer, reserve_for_focused) = {
        let mut subscriptions = frame_subscriptions(host);
        let subscription = subscriptions.get_mut(&client)?;
        let reserve_for_focused = match subscription.pacing {
            Some(_) if !paced => return None,
            None if paced => return None,
            Some(pacing) if !pacing.has_credit() => {
                // Without window nothing is built: the client's report of a push applied wakes
                // it. It was woken for frames it is waiting for: data held back for it.
                drop(subscriptions);
                note_held_back(host, client);
                return None;
            }
            Some(pacing) => pacing.should_reserve_last_credit_for_focused(),
            None => false,
        };
        (
            subscription.targets.clone(),
            subscription.max_history_lines,
            subscription.observer,
            reserve_for_focused,
        )
    };
    let handle = get_handle()?;
    let (built, deferred_unfocused) = if observer {
        let mut ordered_targets: Vec<(SessionId, Uuid)> = targets
            .iter()
            .map(|(session, pane)| (SessionId(*session), *pane))
            .collect();
        let mut focused_by_session = BTreeMap::new();
        for (session, _) in &targets {
            focused_by_session
                .entry(*session)
                .or_insert_with(|| resolve_focused(&handle, *session));
        }
        ordered_targets.sort_by_key(|(session, pane)| {
            focused_by_session.get(&session.0).copied().flatten() != Some(*pane)
        });
        (
            fetch_observed(&handle, &ordered_targets, max_history_lines),
            false,
        )
    } else {
        // Named by the session the client attached to; its scene may show
        // another session's pane, found by its id.
        let session_id = targets
            .first()
            .map_or_else(Uuid::nil, |(session, _)| *session);
        let focused_pane = resolve_focused(&handle, session_id);
        let raw_pane_ids: Vec<Uuid> = targets.iter().map(|(_, pane)| *pane).collect();
        let (pane_ids, deferred) =
            select_paced_pane_ids(&raw_pane_ids, focused_pane, reserve_for_focused);
        (
            fetch_attached(&handle, session_id, &pane_ids, max_history_lines),
            deferred,
        )
    };
    let Ok((frames, still_pending)) = built else {
        // Detached from the session: stop pushing.
        replace_frame_subscription(host, client, None);
        return None;
    };
    if still_pending {
        // More than one message's worth: build the rest once this one is queued.
        wake(host, client);
    }
    if frames.is_empty() && deferred_unfocused {
        // The last credit is the focused pane's, and it has nothing: the client was woken for
        // frames of the panes deferred until a push is applied, held back for it as surely as
        // with no window at all. (A pane flooding beside the focused one is held back this way
        // between every push, never by a window run out.)
        note_held_back(host, client);
        return None;
    }
    if frames.is_empty() {
        // Caught up: nothing is held back for it any more. (While frames keep coming it stays
        // held back between pushes: it has more than its window lets through.)
        let caught_up = paced
            && frame_subscriptions(host)
                .get_mut(&client)
                .is_some_and(|subscription| std::mem::take(&mut subscription.held_back));
        if caught_up {
            report_held_back(host, client, false);
        }
        return None;
    }
    Some((frames, still_pending))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_plugin_sdk::{WireEventSinkError, WirePullSource};

    /// A host that can push to its connected clients, recording each wake.
    #[derive(Default)]
    struct Sink {
        disconnected: Mutex<std::collections::BTreeSet<Uuid>>,
        wakes: Mutex<Vec<Uuid>>,
        held_back: Mutex<Vec<(Uuid, bool)>>,
    }

    impl WireEventSink for Sink {
        fn publish(&self, _event: bmux_ipc::Event) -> Result<(), WireEventSinkError> {
            Ok(())
        }

        fn register_pull_source(
            &self,
            _kind: String,
            _source: WirePullSource,
        ) -> Result<(), WireEventSinkError> {
            Ok(())
        }

        fn wake(&self, recipient: Uuid) -> Result<(), WireEventSinkError> {
            if self.disconnected.lock().unwrap().contains(&recipient) {
                return Err(WireEventSinkError::PublishFailed("disconnected".into()));
            }
            self.wakes.lock().unwrap().push(recipient);
            Ok(())
        }

        fn hold_back(
            &self,
            recipient: Uuid,
            kind: &str,
            held: bool,
        ) -> Result<(), WireEventSinkError> {
            assert_eq!(kind, PACED_FRAME_PUSH_KIND);
            self.held_back.lock().unwrap().push((recipient, held));
            Ok(())
        }
    }

    impl Sink {
        fn take_wakes(&self) -> Vec<Uuid> {
            std::mem::take(&mut *self.wakes.lock().unwrap())
        }

        fn take_held_back(&self) -> Vec<(Uuid, bool)> {
            std::mem::take(&mut *self.held_back.lock().unwrap())
        }
    }

    fn host() -> (crate::runtime::PaneRuntimeHost, Arc<Sink>) {
        let sink = Arc::new(Sink::default());
        let host = crate::runtime::PaneRuntimeHost::new(None)
            .with_wire_sink(Arc::clone(&sink) as Arc<dyn WireEventSink>);
        (host, sink)
    }

    fn pacing(host: &crate::runtime::PaneRuntimeHost, client: Uuid) -> Option<FramePacing> {
        frame_subscriptions(host)
            .get(&client)
            .and_then(|subscription| subscription.pacing)
    }

    #[test]
    fn a_window_is_kept_within_bounds() {
        assert_eq!(FramePacing::new(1, 0).window(), 1);
        assert_eq!(FramePacing::new(1, 2).window(), 2);
        assert_eq!(
            FramePacing::new(1, u32::MAX).window(),
            FramePacing::MAX_WINDOW
        );
    }

    #[test]
    fn pushes_stop_at_the_window_and_resume_as_they_are_applied() {
        let mut pacing = FramePacing::new(7, 2);
        assert!(pacing.has_credit());
        assert_eq!(pacing.send(), 1);
        assert!(pacing.has_credit());
        assert_eq!(pacing.send(), 2);
        assert!(!pacing.has_credit());
        assert_eq!(pacing.applied(7, 1), Ok(true));
        assert!(pacing.has_credit());
        assert_eq!(pacing.send(), 3);
        assert!(!pacing.has_credit());
        // Reports are cumulative: applying through 3 frees both.
        assert_eq!(pacing.applied(7, 3), Ok(true));
        assert_eq!(pacing.send(), 4);
        assert_eq!(pacing.send(), 5);
        assert!(!pacing.has_credit());
    }

    #[test]
    fn stale_reports_change_nothing_and_over_reports_are_refused() {
        let mut pacing = FramePacing::new(3, 2);
        pacing.send();
        pacing.send();
        // Another stream's report, or one already made, frees nothing.
        assert_eq!(pacing.applied(2, 2), Ok(false));
        assert_eq!(pacing.applied(3, 0), Ok(false));
        assert!(!pacing.has_credit());
        // Past the last push sent: refused, and no window is made up.
        assert_eq!(
            pacing.applied(3, 3),
            Err(OverAcknowledged {
                sequence: 3,
                sent: 2
            })
        );
        assert!(!pacing.has_credit());
        assert_eq!(pacing.applied(3, 2), Ok(true));
        assert_eq!(pacing.applied(3, 1), Ok(false));
        assert!(pacing.has_credit());
    }

    #[test]
    fn a_report_that_frees_window_wakes_the_client() {
        let (host, sink) = host();
        let client = Uuid::from_u128(1);
        let started = subscribe_paced_frames(
            &host,
            client,
            Uuid::from_u128(9),
            vec![Uuid::from_u128(5)],
            0,
            2,
        )
        .expect("paced");
        assert_eq!(started.window(), 2);
        assert_eq!(sink.take_wakes(), vec![client]);
        let stream = started.stream();
        assert_eq!(count_paced_push(&host, client), (stream, 1));
        assert_eq!(count_paced_push(&host, client), (stream, 2));
        assert!(!pacing(&host, client).unwrap().has_credit());
        // Without window nothing is built (and the runtime is not asked).
        assert!(pull_paced_frames(&host, client).is_none());
        // Nor does the unpaced source serve a paced client.
        assert!(pull_frames(&host, client).is_none());

        paced_frames_applied(&host, client, stream, 1).unwrap();
        assert_eq!(sink.take_wakes(), vec![client]);
        assert!(pacing(&host, client).unwrap().has_credit());
        // A repeated or stale report frees nothing and wakes no one.
        paced_frames_applied(&host, client, stream, 1).unwrap();
        paced_frames_applied(&host, client, stream - 1, 2).unwrap();
        assert_eq!(sink.take_wakes(), Vec::<Uuid>::new());
        assert!(paced_frames_applied(&host, client, stream, 3).is_err());
        assert_eq!(sink.take_wakes(), Vec::<Uuid>::new());
        // A client that is not paced may report: nothing happens.
        paced_frames_applied(&host, Uuid::from_u128(2), stream, 1).unwrap();
    }

    #[test]
    fn frames_waiting_without_window_are_reported_held_back_until_caught_up() {
        let (host, sink) = host();
        let client = Uuid::from_u128(1);
        let session = Uuid::from_u128(9);
        let pane = Uuid::from_u128(5);
        let stream = subscribe_paced_frames(&host, client, session, vec![pane], 0, 1)
            .unwrap()
            .stream();
        count_paced_push(&host, client);
        // Woken (new output) without window: held back, reported once.
        assert!(pull_paced_frames(&host, client).is_none());
        assert!(pull_paced_frames(&host, client).is_none());
        assert_eq!(sink.take_held_back(), vec![(client, true)]);
        // Window back: it stays held back while frames keep coming (only catching up, with no
        // frames left to build, ends it, which needs the runtime this test has none of).
        paced_frames_applied(&host, client, stream, 1).unwrap();
        assert!(pull_paced_frames(&host, client).is_none());
        count_paced_push(&host, client);
        assert!(pull_paced_frames(&host, client).is_none());
        assert_eq!(sink.take_held_back(), Vec::new());

        // A subscription replaced or ended while holding back holds none any more.
        subscribe_paced_frames(&host, client, session, vec![pane], 0, 1).unwrap();
        assert_eq!(sink.take_held_back(), vec![(client, false)]);
        count_paced_push(&host, client);
        assert!(pull_paced_frames(&host, client).is_none());
        assert!(subscribe_paced_frames(&host, client, session, Vec::new(), 0, 1).is_none());
        assert_eq!(sink.take_held_back(), vec![(client, true), (client, false)]);
    }

    #[test]
    fn starting_replicas_over_wakes_only_a_pushed_client() {
        let (host, sink) = host();
        let (pushed, other) = (Uuid::from_u128(1), Uuid::from_u128(2));
        subscribe_paced_frames(
            &host,
            pushed,
            Uuid::from_u128(9),
            vec![Uuid::from_u128(5)],
            0,
            2,
        )
        .unwrap();
        sink.take_wakes();
        frames_reset(&host, pushed);
        frames_reset(&host, other);
        assert_eq!(sink.take_wakes(), vec![pushed]);
    }

    #[test]
    fn subscribing_again_starts_a_stream_with_the_whole_window() {
        let (host, _sink) = host();
        let client = Uuid::from_u128(1);
        let session = Uuid::from_u128(9);
        let first =
            subscribe_paced_frames(&host, client, session, vec![Uuid::from_u128(5)], 0, 1).unwrap();
        count_paced_push(&host, client);
        assert!(!pacing(&host, client).unwrap().has_credit());
        // Its pushes were lost with the replicas: the client starts over.
        let second =
            subscribe_paced_frames(&host, client, session, vec![Uuid::from_u128(5)], 0, 1).unwrap();
        assert!(second.stream() > first.stream());
        assert!(pacing(&host, client).unwrap().has_credit());
        // The old stream's late report is ignored.
        paced_frames_applied(&host, client, first.stream(), 1).unwrap();
        assert_eq!(count_paced_push(&host, client), (second.stream(), 1));
    }

    #[test]
    fn unsubscribing_or_disconnecting_forgets_the_client() {
        let (host, sink) = host();
        let client = Uuid::from_u128(1);
        let session = Uuid::from_u128(9);
        let pane = Uuid::from_u128(5);
        subscribe_paced_frames(&host, client, session, vec![pane], 0, 2).unwrap();
        assert!(subscribe_paced_frames(&host, client, session, Vec::new(), 0, 2).is_none());
        assert!(frame_subscriptions(&host).is_empty());
        // A push built while it unsubscribed is sent outside any stream.
        assert_eq!(count_paced_push(&host, client), (0, 0));

        subscribe_paced_frames(&host, client, session, vec![pane], 0, 2).unwrap();
        subscribe(&host, client, session, vec![pane], 1024);
        producer_barriers_changed(&host, [client]);
        forget_client(&host, client);
        assert!(frame_subscriptions(&host).is_empty());
        assert!(subscriptions(&host).is_empty());
        assert!(barriers_changed(&host).is_empty());

        // A client that cannot be reached is not subscribed.
        sink.disconnected.lock().unwrap().insert(client);
        assert!(subscribe_paced_frames(&host, client, session, vec![pane], 0, 2).is_none());
        assert!(frame_subscriptions(&host).is_empty());
    }

    /// Change the spacing of `client`'s pushes.
    fn spacing(
        host: &crate::runtime::PaneRuntimeHost,
        client: Uuid,
        change: impl FnOnce(&mut PushSpacing),
    ) {
        change(&mut frame_subscriptions(host).get_mut(&client).unwrap().spacing);
    }

    /// Paced pushes to `client` until one has to keep its gap, which then does not end.
    fn push_until_gapped(host: &crate::runtime::PaneRuntimeHost, client: Uuid, stream: u64) {
        for _ in 0..100 {
            spacing(host, client, PushSpacing::hold);
            if waits_for_gap(host, client) {
                assert!(next_paced_push(host, client, || panic!("built early")).is_none());
                return;
            }
            // More output arrived while the frame was built, as in a flood it always has.
            let build = || Some((vec![dummy_frame(Uuid::from_u128(5))], true));
            let push = next_paced_push(host, client, build).expect("a push");
            paced_frames_applied(host, client, stream, push.sequence).unwrap();
        }
        panic!("pushes never kept a gap");
    }

    #[switchy_async::test]
    async fn a_push_held_for_its_gap_is_woken_when_it_ends_or_input_arrives() {
        let (host, sink) = host();
        let (client, other) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let session = Uuid::from_u128(9);
        let pane = Uuid::from_u128(5);
        let subscribed = |client| {
            subscribe_paced_frames(&host, client, session, vec![pane], 0, 8)
                .unwrap()
                .stream()
        };
        let stream = subscribed(client);
        subscribed(other);
        push_until_gapped(&host, client, stream);
        // One client's gap is not another's.
        assert!(!waits_for_gap(&host, other));
        sink.take_wakes();

        // Nothing more happens, and it is woken for the last state.
        while !sink.take_wakes().contains(&client) {
            bmux_plugin_sdk::rt::time::sleep(Duration::from_millis(1)).await;
        }

        // From here on nothing awaits, so no gap's timer runs: the wakes are the input's and the
        // report's.
        spacing(&host, client, PushSpacing::end);
        push_until_gapped(&host, client, stream);
        sink.take_wakes();
        client_input(&host, client);
        assert_eq!(sink.take_wakes(), vec![client]);
        assert!(!waits_for_gap(&host, client));

        // The push after it goes as soon as the client has applied that one.
        let build = || Some((vec![dummy_frame(pane)], true));
        let push = next_paced_push(&host, client, build).expect("a push");
        spacing(&host, client, PushSpacing::hold);
        assert!(waits_for_gap(&host, client));
        sink.take_wakes();
        paced_frames_applied(&host, client, stream, push.sequence).unwrap();
        assert_eq!(sink.take_wakes(), vec![client]);
        assert!(!waits_for_gap(&host, client));
    }

    #[test]
    fn off_the_host_runtime_no_push_waits() {
        let (host, _sink) = host();
        let client = Uuid::from_u128(1);
        subscribe_paced_frames(
            &host,
            client,
            Uuid::from_u128(9),
            vec![Uuid::from_u128(5)],
            0,
            8,
        )
        .unwrap();
        for _ in 0..7 {
            assert!(!waits_for_gap(&host, client));
            count_paced_push(&host, client);
        }
    }

    fn dummy_frame(pane_id: Uuid) -> bmux_pane_runtime_state::AttachPaneFrame {
        bmux_pane_runtime_state::AttachPaneFrame {
            pane_id,
            sync_update_active: false,
            sync_updates_ended: 0,
            encoded: vec![1],
            replay_markers: Vec::new(),
            clipboard_writes: Vec::new(),
        }
    }

    #[test]
    fn prioritize_focused_pane_places_focused_first_and_preserves_other_order() {
        let p1 = Uuid::from_u128(1);
        let p2 = Uuid::from_u128(2);
        let p3 = Uuid::from_u128(3);
        let p4 = Uuid::from_u128(4);

        let mut panes = vec![p1, p2, p3, p4];
        prioritize_focused_pane(&mut panes, Some(p3));
        assert_eq!(panes, vec![p3, p1, p2, p4]);

        // Already first or absent leaves order unchanged.
        prioritize_focused_pane(&mut panes, Some(p3));
        assert_eq!(panes, vec![p3, p1, p2, p4]);
        prioritize_focused_pane(&mut panes, Some(Uuid::from_u128(99)));
        assert_eq!(panes, vec![p3, p1, p2, p4]);
        prioritize_focused_pane(&mut panes, None);
        assert_eq!(panes, vec![p3, p1, p2, p4]);
    }

    #[test]
    fn pacing_reserves_last_credit_for_focused_when_window_gt_one_and_never_starves_window_one() {
        let mut window_one = FramePacing::new(1, 1);
        assert_eq!(window_one.remaining_credits(), 1);
        assert!(!window_one.should_reserve_last_credit_for_focused());
        window_one.send();
        assert_eq!(window_one.remaining_credits(), 0);
        assert!(!window_one.has_credit());
        assert!(!window_one.should_reserve_last_credit_for_focused());

        let mut window_two = FramePacing::new(2, 2);
        assert_eq!(window_two.remaining_credits(), 2);
        assert!(!window_two.should_reserve_last_credit_for_focused());
        window_two.send();
        assert_eq!(window_two.remaining_credits(), 1);
        assert!(window_two.should_reserve_last_credit_for_focused());
        window_two.send();
        assert_eq!(window_two.remaining_credits(), 0);
        assert!(!window_two.has_credit());
        assert!(!window_two.should_reserve_last_credit_for_focused());
        window_two.applied(2, 1).unwrap();
        assert_eq!(window_two.remaining_credits(), 1);
        assert!(window_two.should_reserve_last_credit_for_focused());
        window_two.applied(2, 2).unwrap();
        assert_eq!(window_two.remaining_credits(), 2);
        assert!(!window_two.should_reserve_last_credit_for_focused());
    }

    #[test]
    fn build_frames_orders_focused_first_and_reserves_final_credit_for_focused_pane() {
        let (host, _sink) = host();
        let client = Uuid::from_u128(1);
        let session = Uuid::from_u128(9);
        let unfocused = Uuid::from_u128(10);
        let focused = Uuid::from_u128(20);
        update_focused_panes(&host, BTreeMap::from([(session, focused)]));

        let stream = subscribe_paced_frames(&host, client, session, vec![unfocused, focused], 0, 2)
            .unwrap()
            .stream();

        let requested_order = Mutex::new(Vec::<Vec<Uuid>>::new());
        let pull_with_dirty = |dirty: &[Uuid]| -> Option<Vec<Uuid>> {
            let dirty_set: std::collections::BTreeSet<Uuid> = dirty.iter().copied().collect();
            let (frames, _) = build_frames_with(
                &host,
                client,
                true,
                || Some(()),
                |(), sid| focused_panes(&host).get(&sid).copied(),
                |(), _, _| Ok((Vec::new(), false)),
                |(), _sid, pane_ids, _| {
                    requested_order.lock().unwrap().push(pane_ids.to_vec());
                    let built = pane_ids
                        .iter()
                        .copied()
                        .filter(|id| dirty_set.contains(id))
                        .map(dummy_frame)
                        .collect();
                    Ok((built, false))
                },
            )?;
            count_paced_push(&host, client);
            Some(frames.into_iter().map(|f| f.pane_id).collect())
        };

        // Credit 1 of 2: both panes requested with focused pane ordered FIRST.
        let sent1 = pull_with_dirty(&[unfocused]).expect("unfocused sent with 2 credits");
        assert_eq!(sent1, vec![unfocused]);
        assert_eq!(
            requested_order.lock().unwrap().last().unwrap(),
            &vec![focused, unfocused]
        );
        assert_eq!(pacing(&host, client).unwrap().remaining_credits(), 1);

        // Only 1 credit left: unfocused flood must NOT consume the reserved final credit.
        assert!(pull_with_dirty(&[unfocused]).is_none());
        assert_eq!(
            requested_order.lock().unwrap().last().unwrap(),
            &vec![focused]
        );
        assert_eq!(pacing(&host, client).unwrap().remaining_credits(), 1);

        // Focused pane update immediately uses the reserved final credit.
        let sent2 = pull_with_dirty(&[focused, unfocused]).expect("focused uses reserved credit");
        assert_eq!(sent2, vec![focused]);
        assert_eq!(pacing(&host, client).unwrap().remaining_credits(), 0);

        // Once both pushes are acknowledged, credits return to 2 and unfocused resumes.
        paced_frames_applied(&host, client, stream, 2).unwrap();
        let sent3 = pull_with_dirty(&[unfocused]).expect("unfocused resumes after ack");
        assert_eq!(sent3, vec![unfocused]);
    }

    #[test]
    fn unfocused_frames_deferred_for_the_focused_pane_are_reported_held_back() {
        let (host, sink) = host();
        let client = Uuid::from_u128(1);
        let session = Uuid::from_u128(9);
        let unfocused = Uuid::from_u128(10);
        let focused = Uuid::from_u128(20);
        update_focused_panes(&host, BTreeMap::from([(session, focused)]));
        let stream = subscribe_paced_frames(&host, client, session, vec![unfocused, focused], 0, 2)
            .unwrap()
            .stream();
        // Only the unfocused pane has output, as beside a focused shell while another floods.
        let pull = || {
            build_frames_with(
                &host,
                client,
                true,
                || Some(()),
                |(), sid| focused_panes(&host).get(&sid).copied(),
                |(), _, _| Ok((Vec::new(), false)),
                |(), _sid, pane_ids, _| {
                    let built = pane_ids
                        .iter()
                        .copied()
                        .filter(|id| *id == unfocused)
                        .map(dummy_frame)
                        .collect();
                    Ok((built, false))
                },
            )
            .map(|(frames, _)| {
                count_paced_push(&host, client);
                frames
            })
        };

        assert!(pull().is_some());
        assert_eq!(sink.take_held_back(), Vec::new());
        // One push in flight, the last credit the focused pane's: the flood waits, held back,
        // though the window has not run out.
        assert!(pull().is_none());
        assert!(pull().is_none());
        assert_eq!(sink.take_held_back(), vec![(client, true)]);
        // Applied: the flood is sent again, and stays held back between pushes.
        paced_frames_applied(&host, client, stream, 1).unwrap();
        assert!(pull().is_some());
        assert!(pull().is_none());
        assert_eq!(sink.take_held_back(), Vec::new());
    }

    #[test]
    fn build_frames_window_one_never_starves_unfocused_panes() {
        let (host, _sink) = host();
        let client = Uuid::from_u128(1);
        let session = Uuid::from_u128(9);
        let unfocused = Uuid::from_u128(10);
        let focused = Uuid::from_u128(20);
        update_focused_panes(&host, BTreeMap::from([(session, focused)]));

        let stream = subscribe_paced_frames(&host, client, session, vec![unfocused, focused], 0, 1)
            .unwrap()
            .stream();

        let requested = Mutex::new(Vec::<Vec<Uuid>>::new());
        let (frames, _) = build_frames_with(
            &host,
            client,
            true,
            || Some(()),
            |(), sid| focused_panes(&host).get(&sid).copied(),
            |(), _, _| Ok((Vec::new(), false)),
            |(), _sid, pane_ids, _| {
                requested.lock().unwrap().push(pane_ids.to_vec());
                Ok((vec![dummy_frame(unfocused)], false))
            },
        )
        .expect("window == 1 must allow unfocused pane to make progress");
        count_paced_push(&host, client);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].pane_id, unfocused);
        // Focused pane is still ordered first in the batch.
        assert_eq!(
            requested.lock().unwrap().as_slice(),
            &[vec![focused, unfocused]]
        );
        // After ack, credit returns to 1 and unfocused can still send.
        paced_frames_applied(&host, client, stream, 1).unwrap();
        assert!(pacing(&host, client).unwrap().has_credit());
    }

    #[switchy_async::test]
    async fn paced_frames_applied_provider_updates_credits_and_wakes_without_nested_rpcs() {
        use bmux_pane_runtime_plugin_api::attach_paced_frames_v1::v1::AttachPacedFramesV1 as _;
        use bmux_pane_runtime_plugin_api::attach_runtime_state::AttachStateError;
        use bmux_plugin_sdk::{
            ApiVersion, HostConnectionInfo, HostMetadata, HostScope, NativeServiceContext,
            ProviderId, RegisteredService, ServiceKind, ServiceRequest,
        };

        let (host, sink) = host();
        let client = crate::ids::new_uuid();
        let observer = crate::ids::new_uuid();
        let session = crate::ids::new_uuid();
        let pane = crate::ids::new_uuid();

        let stream = subscribe_paced_frames(&host, client, session, vec![pane], 0, 1)
            .expect("paced subscription should register")
            .stream();
        assert_eq!(sink.take_wakes(), vec![client]);
        count_paced_push(&host, client);
        assert!(!pacing(&host, client).unwrap().has_credit());

        let plugin = crate::PaneRuntimePlugin::default();
        *plugin.host.write().unwrap() = host.clone();

        let make_call = |caller_client_id: Option<Uuid>| {
            let ctx = NativeServiceContext {
                host_service_port: Some(bmux_plugin_sdk::PluginHostServices::new(|request| {
                    panic!(
                        "paced applied fast path must make zero host RPCs; got {}/{}",
                        request.interface, request.operation
                    );
                })),
                plugin_id: "bmux.pane_runtime".into(),
                request: ServiceRequest {
                    caller_plugin_id: "bmux.cli".into(),
                    service: RegisteredService {
                        capability: HostScope::new("bmux.pane_runtime.read").unwrap(),
                        kind: ServiceKind::Command,
                        interface_id: "attach-paced-frames-v1".into(),
                        provider: ProviderId::Plugin("bmux.pane_runtime".into()),
                    },
                    operation: "applied".into(),
                    payload: Vec::new(),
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
                    config_dir_candidates: Vec::new(),
                    runtime_dir: String::new(),
                    data_dir: String::new(),
                    state_dir: String::new(),
                },
                settings: None,
                plugin_settings_map: BTreeMap::new().into(),
                caller_client_id,
                cancellation: bmux_plugin_sdk::CancellationToken::default(),
                host_kernel_bridge: None,
            };
            bmux_plugin_sdk::author::Call::detached().with_service_context(Arc::new(ctx))
        };

        // Valid ack frees credit and wakes push delivery with zero nested RPCs.
        let result = plugin.applied(&make_call(Some(client)), stream, 1).await;
        assert_eq!(result.unwrap(), Ok(()));
        assert!(pacing(&host, client).unwrap().has_credit());
        assert_eq!(sink.take_wakes(), vec![client]);

        // Over-acknowledgement is still rejected.
        let over = plugin.applied(&make_call(Some(client)), stream, 2).await;
        assert!(matches!(over.unwrap(), Err(AttachStateError::Failed { .. })));

        // Missing caller client id returns NotAttached.
        let missing = plugin.applied(&make_call(None), stream, 1).await;
        assert_eq!(missing.unwrap(), Err(AttachStateError::NotAttached));

        // Observers are still refused.
        crate::handlers::attach_commands::mark_test_observer(
            &host,
            ClientId(observer),
            SessionId(session),
        );
        let denied = plugin.applied(&make_call(Some(observer)), stream, 1).await;
        assert!(denied.is_err());
    }
}
