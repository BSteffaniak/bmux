//! Fetching the images of an attachment's panes without holding the attach loop.
//!
//! The server says where images are and names their bytes (`attach-image-contents-v1`). The bytes
//! this client does not hold are fetched in parts by a background task, over the attachment's
//! async service route (see [`background_call`](super::background_call)): keys and frames go
//! ahead of them, and [`Pace`] keeps what is under way small enough that they need not wait
//! behind it on the wire. An image shows once all of its bytes arrived and match their checksum.
//!
//! New placements are asked for only when the last ones' contents are in, so that a program
//! replacing its image faster than the connection carries it still shows some of them.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use bmux_attach_image_protocol::{
    ALL_IMAGES, AttachImageProtocol, AttachPaneImage, AttachPaneImageDelta, CompressionId,
};
use bmux_pane_runtime_plugin_api::attach_image_contents_v1::{
    ContentCompression, ContentError, ContentPart, ImageContent, ImageProtocol, PaneImage,
    PaneImageDeltas, client as contents,
};
use bmux_pane_runtime_plugin_api::attach_runtime_state::client as state;
use bmux_plugin_sdk::TypedDispatchClient;
use switchy_async::stream::{FuturesUnordered, StreamExt};
use switchy_async::sync::{Notify, mpsc};
use switchy_async::time::Instant;
use switchy_uuid::Uuid;

use super::super::ATTACH_TRANSIENT_STATUS_TTL;
use super::background_call::BackgroundCall;
use super::image_pace::{MAX_CALLS, Pace};
use super::pane_images::AwaitedImage;
use super::scrollback_fetch::{HISTORY_IMAGES_MISSING, MissingImages, Request};
use super::state::{AttachDirtySource, AttachViewState};

/// The largest content fetched; larger ones are not decoded either.
const MAX_CONTENT: u64 = 16 << 20;
/// How often a fetch is tried before its image is given up.
const ATTEMPTS: u32 = 4;

/// The pause before a try, after `failed` failed ones.
const fn pause(failed: u32) -> Duration {
    Duration::from_millis(125 << failed)
}

/// Which images were asked for: those of `panes`, each since the sequence the view had.
#[derive(Debug, Clone)]
pub(super) struct Asked {
    pub session: Uuid,
    pub panes: Vec<Uuid>,
    pub since: Vec<u64>,
}

#[derive(Debug)]
pub(super) enum Answer {
    Deltas(PaneImageDeltas),
    /// From a server without `attach-image-contents-v1`.
    Whole(Vec<AttachPaneImageDelta>),
    /// The server has no `attach-image-contents-v1`.
    NoContents,
}

#[derive(Debug, Clone)]
pub(super) enum Fetched {
    Content(Arc<[u8]>),
    /// No pane shows it any more.
    Gone,
    GivenUp,
}

/// An image whose bytes are being fetched.
#[derive(Debug)]
struct Waiting {
    session: Uuid,
    pane: Uuid,
    /// The placement is of this sequence, and void once the view has another.
    sequence: u64,
    image: PaneImage,
}

/// Something the fetch made progress with; see [`ImageFetch::apply`].
#[derive(Debug)]
pub(super) enum Progress {
    Answered(Result<Answer, String>),
    Fetched(u64, Fetched),
    /// Every content of the last answer is in or given up.
    Complete,
    /// A failed request may be tried again.
    RetryDue,
    /// A content of frozen history is in or given up.
    History(u64, Fetched),
}

/// What applying some progress calls for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Applied {
    /// The images the view shows changed.
    pub updated: bool,
    /// Ask for the images again.
    pub ask_again: bool,
}

/// See the [module documentation](self).
pub(super) struct ImageFetch {
    remote: bool,
    /// Set once the server said it has no `attach-image-contents-v1`.
    no_contents: bool,
    pace: Arc<SharedPace>,
    asked: Option<Asked>,
    answer: BackgroundCall<Result<Answer, String>>,
    waiting: Vec<Waiting>,
    /// The images of each pane as the server stacks them, lowest first, with those waiting.
    stacks: BTreeMap<Uuid, Vec<u64>>,
    /// The contents being fetched, as they arrive. The task ends with its receiver.
    arriving: Option<mpsc::UnboundedReceiver<(u64, Fetched)>>,
    /// Images changed while the contents were under way.
    stale: bool,
    failed: u32,
    retry_at: Option<Instant>,
    /// The frozen windows whose images are being fetched, by pane.
    history: BTreeMap<Uuid, HistoryWindow>,
    /// The contents they wait for, each with its task, which ends with its receiver.
    history_contents: BTreeMap<u64, mpsc::UnboundedReceiver<(u64, Fetched)>>,
}

/// A frozen window some of whose images are not there yet.
#[derive(Debug)]
struct HistoryWindow {
    shown: Request,
    wanted: BTreeSet<u64>,
    /// Asked for already: not again for this window, whatever became of them.
    asked: BTreeSet<u64>,
}

impl ImageFetch {
    /// For a connection to a server on another machine if `remote`.
    pub(super) fn new(remote: bool) -> Self {
        Self {
            remote,
            no_contents: false,
            pace: Arc::new(SharedPace::new(remote)),
            asked: None,
            answer: BackgroundCall::new(),
            waiting: Vec::new(),
            stacks: BTreeMap::new(),
            arriving: None,
            stale: false,
            failed: 0,
            retry_at: None,
            history: BTreeMap::new(),
            history_contents: BTreeMap::new(),
        }
    }

    /// Whether the images may be asked for.
    pub(super) const fn idle(&self) -> bool {
        !self.answer.running() && self.arriving.is_none() && self.retry_at.is_none()
    }

    /// Whether an answer only names the images' bytes, as far as is known.
    pub(super) const fn answers_are_small(&self) -> bool {
        !self.no_contents
    }

    /// Whether asking is quick enough to do before the frame is drawn.
    pub(super) const fn answers_at_once(&self) -> bool {
        !self.remote && self.answers_are_small()
    }

    /// The connection was replaced, by one to a server on another machine if `remote`.
    pub(super) fn reconnected(&mut self, remote: bool) {
        *self = Self::new(remote);
    }

    /// Drop what is under way; contents already fetched are kept.
    pub(super) fn cancel(&mut self) {
        self.answer.cancel();
        self.asked = None;
        self.waiting.clear();
        self.arriving = None;
        self.stale = false;
        self.retry_at = None;
    }

    /// Ask for `asked` in the background.
    pub(super) fn ask(&mut self, services: &bmux_plugin::AsyncServiceClient, asked: Asked) {
        self.cancel();
        let (whole, request) = (self.no_contents, asked.clone());
        self.asked = Some(asked);
        self.answer.start(services, move |services| {
            request_answer(services.with_backpressure(), request, whole)
        });
    }

    /// The next progress; pending while nothing is under way. Dropping the future loses none.
    pub(super) async fn progress(&mut self) -> Progress {
        let (answer, arriving, retry_at) = (&mut self.answer, &mut self.arriving, self.retry_at);
        let live =
            async {
                if answer.running() {
                    return Progress::Answered(answer.finished().await.unwrap_or_else(|_| {
                        Err("the request ended without an answer".to_owned())
                    }));
                }
                if let Some(arriving) = arriving {
                    return match arriving.recv().await {
                        Some((id, fetched)) => Progress::Fetched(id, fetched),
                        None => Progress::Complete,
                    };
                }
                match retry_at {
                    Some(at) => switchy_async::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
                Progress::RetryDue
            };
        let contents = &mut self.history_contents;
        let history = std::future::poll_fn(|context| {
            for (id, arriving) in contents.iter_mut() {
                if let Poll::Ready(fetched) = arriving.poll_recv(context) {
                    // A task that ended without a word gave up.
                    return Poll::Ready(fetched.unwrap_or((*id, Fetched::GivenUp)));
                }
            }
            Poll::Pending
        });
        switchy_async::select! {
            progress = live => progress,
            (id, fetched) = history => Progress::History(id, fetched),
        }
    }

    /// The window of `shown` is on screen without the images of `missing`: fetch them, and no
    /// longer what only the pane's last window needed.
    pub(super) fn show_history<C>(
        &mut self,
        view: &mut AttachViewState,
        services: Option<&C>,
        shown: Request,
        missing: Option<MissingImages>,
    ) where
        C: TypedDispatchClient + Clone + Send + Sync + 'static,
    {
        let last = self.history.remove(&shown.pane);
        if let Some(MissingImages { epoch, contents }) = missing
            && let Some(services) = services
        {
            let asked = last.filter(|last| last.shown.same_window(&shown));
            let mut window = HistoryWindow {
                shown,
                wanted: BTreeSet::new(),
                asked: asked.map_or_default(|last| last.asked),
            };
            for content in contents {
                let id = content.id;
                if view.held_images.lock().get(id).is_some() {
                    // It arrived while the window was read.
                    view.history_images_due.insert(shown.pane);
                } else if window.asked.insert(id) {
                    window.wanted.insert(id);
                    self.history_contents.entry(id).or_insert_with(|| {
                        let (sender, arriving) = mpsc::unbounded_channel();
                        switchy_async::task::spawn(fetch_contents(
                            services.clone(),
                            Arc::clone(&self.pace),
                            (shown.session, epoch),
                            vec![content],
                            sender,
                        ));
                        arriving
                    });
                }
            }
            if !window.asked.is_empty() {
                self.history.insert(shown.pane, window);
            }
        }
        self.drop_unwanted();
    }

    /// Stop fetching for windows the view no longer shows.
    pub(super) fn leave_history(&mut self, view: &AttachViewState) {
        if self.history.is_empty() {
            return;
        }
        let moving = view.scrollback_fetch.is_some();
        self.history.retain(|pane, window| {
            view.attached_id == window.shown.session
                && view.scrollback_for(*pane).is_some_and(|scrolled| {
                    // While the next window is read, it may turn out to need the same images.
                    scrolled.pin == window.shown.pin
                        && (moving || scrolled.offset == window.shown.offset)
                })
        });
        self.drop_unwanted();
    }

    fn drop_unwanted(&mut self) {
        let windows = &self.history;
        self.history_contents
            .retain(|id, _| windows.values().any(|window| window.wanted.contains(id)));
    }

    fn history_fetched(&mut self, view: &mut AttachViewState, id: u64, fetched: &Fetched) {
        self.history_contents.remove(&id);
        if let Fetched::Content(bytes) = fetched {
            view.held_images.lock().insert(id, bytes);
        }
        for (pane, window) in &mut self.history {
            if !window.wanted.remove(&id) {
                continue;
            }
            if matches!(fetched, Fetched::Content(_)) {
                view.history_images_due.insert(*pane);
            } else {
                view.set_transient_status(
                    HISTORY_IMAGES_MISSING,
                    switchy_time::instant_now(),
                    ATTACH_TRANSIENT_STATUS_TTL,
                );
            }
        }
    }

    /// Take in `progress`: show what can be shown, and fetch the contents that are missing over
    /// `services`.
    pub(super) fn apply<C>(
        &mut self,
        view: &mut AttachViewState,
        services: Option<&C>,
        progress: Progress,
    ) -> Applied
    where
        C: TypedDispatchClient + Clone + Send + Sync + 'static,
    {
        match progress {
            Progress::Answered(Ok(answer)) => {
                self.failed = 0;
                let Some(asked) = self.asked.take() else {
                    return Applied::default();
                };
                self.answered(view, services, &asked, answer)
            }
            Progress::Answered(Err(error)) => {
                self.asked = None;
                self.failed += 1;
                if self.failed < ATTEMPTS {
                    switchy_log::debug!(%error, "asking for pane images failed");
                    self.retry_at = Some(Instant::now() + pause(self.failed));
                } else {
                    switchy_log::warn!(%error, "pane images could not be asked for");
                    self.failed = 0;
                    let panes: Vec<_> = view.awaited_images.keys().copied().collect();
                    view.awaited_images.clear();
                    let mut updated = false;
                    for pane in panes {
                        updated |= drop_stand_ins(view, pane);
                    }
                    return Applied {
                        updated,
                        ask_again: false,
                    };
                }
                Applied::default()
            }
            Progress::Fetched(id, fetched) => self.fetched(view, id, &fetched),
            Progress::Complete => {
                self.arriving = None;
                self.waiting.clear();
                Applied {
                    updated: false,
                    ask_again: std::mem::take(&mut self.stale),
                }
            }
            Progress::History(id, fetched) => {
                self.history_fetched(view, id, &fetched);
                Applied::default()
            }
            Progress::RetryDue => {
                self.retry_at = None;
                Applied {
                    updated: false,
                    ask_again: true,
                }
            }
        }
    }

    pub(super) fn answered<C>(
        &mut self,
        view: &mut AttachViewState,
        services: Option<&C>,
        asked: &Asked,
        answer: Answer,
    ) -> Applied
    where
        C: TypedDispatchClient + Clone + Send + Sync + 'static,
    {
        let awaited: Vec<_> = (asked.panes.iter())
            .filter(|pane| view.awaited_images.remove(pane).is_some())
            .copied()
            .collect();
        let mut applied = self.take_answer(view, services, asked, answer);
        for pane in awaited {
            // What stood in for them goes.
            if !view.awaited_images.contains_key(&pane) {
                applied.updated |= drop_stand_ins(view, pane);
            }
        }
        applied
    }

    fn take_answer<C>(
        &mut self,
        view: &mut AttachViewState,
        services: Option<&C>,
        asked: &Asked,
        answer: Answer,
    ) -> Applied
    where
        C: TypedDispatchClient + Clone + Send + Sync + 'static,
    {
        let mut applied = Applied::default();
        let mut current = |view: &AttachViewState, pane: Uuid| {
            let current = asked.is_current(view, pane);
            applied.ask_again |= !current;
            current
        };
        match answer {
            Answer::NoContents => {
                self.no_contents = true;
                applied.ask_again = true;
            }
            Answer::Whole(deltas) => {
                for delta in deltas {
                    if current(view, delta.pane_id) {
                        applied.updated |= place(
                            view,
                            delta.pane_id,
                            delta.sequence,
                            &delta.removed,
                            delta.added,
                        );
                        // It gives them as they changed. Ids count up as images are placed.
                        if let Some(images) = view.pane_images.get_mut(&delta.pane_id) {
                            images.sort_by_key(|image| image.id);
                        }
                    }
                }
            }
            Answer::Deltas(answer) => {
                let held = view.held_images.clone();
                held.lock().enter(answer.epoch);
                self.waiting.clear();
                self.stacks.retain(|pane, _| has_pane(view, *pane));
                let mut missing = BTreeMap::new();
                for delta in answer.deltas {
                    if !current(view, delta.pane_id) {
                        continue;
                    }
                    let stack = self.stacks.entry(delta.pane_id).or_default();
                    if view
                        .image_sequences
                        .get(&delta.pane_id)
                        .is_none_or(|it| *it == 0)
                        || delta.removed.contains(&ALL_IMAGES)
                    {
                        stack.clear();
                    }
                    // Without a list of what was removed, it names again what is known.
                    stack.retain(|id| {
                        !delta.removed.contains(id)
                            && !delta.added.iter().any(|image| image.id == *id)
                    });
                    stack.extend(delta.added.iter().map(|image| image.id));
                    let mut ready = Vec::new();
                    for image in delta.added {
                        let bytes = held.lock().get(image.content.id);
                        if let Some(bytes) = bytes {
                            ready.push(placed(&image, bytes));
                        } else {
                            missing.insert(image.content.id, image.content.clone());
                            (view.awaited_images.entry(delta.pane_id).or_default())
                                .push(AwaitedImage::of(&image));
                            self.waiting.push(Waiting {
                                session: asked.session,
                                pane: delta.pane_id,
                                sequence: delta.sequence,
                                image,
                            });
                        }
                    }
                    applied.updated |=
                        place(view, delta.pane_id, delta.sequence, &delta.removed, ready);
                    if let Some(images) = view.pane_images.get_mut(&delta.pane_id) {
                        sort_as(images, stack);
                    }
                }
                if let Some(services) = services
                    && !missing.is_empty()
                {
                    let mut missing: Vec<_> = missing.into_values().collect();
                    // What takes least shows first.
                    missing.sort_by_key(|content| content.length);
                    let (sender, arriving) = mpsc::unbounded_channel();
                    self.arriving = Some(arriving);
                    switchy_async::task::spawn(fetch_contents(
                        services.clone(),
                        Arc::clone(&self.pace),
                        (asked.session, answer.epoch),
                        missing,
                        sender,
                    ));
                }
            }
        }
        applied
    }

    fn fetched(&mut self, view: &mut AttachViewState, id: u64, fetched: &Fetched) -> Applied {
        let bytes = match fetched {
            Fetched::Content(bytes) => Some(bytes),
            Fetched::Gone => {
                self.stale = true;
                None
            }
            Fetched::GivenUp => None,
        };
        if let Some(bytes) = bytes {
            view.held_images.lock().insert(id, bytes);
        }
        let mut updated = false;
        let waiting = std::mem::take(&mut self.waiting);
        for image in waiting {
            if image.image.content.id != id {
                self.waiting.push(image);
            } else if let Some(bytes) = bytes {
                let sequence = view.image_sequences.get(&image.pane).copied().unwrap_or(0);
                if view.attached_id == image.session && !has_pane(view, image.pane) {
                    // Closed meanwhile.
                } else if view.attached_id == image.session && sequence == image.sequence {
                    no_longer_awaited(view, image.pane, image.image.id);
                    let images = view.pane_images.entry(image.pane).or_default();
                    images.push(placed(&image.image, Arc::clone(bytes)));
                    if let Some(stack) = self.stacks.get(&image.pane) {
                        sort_as(images, stack);
                    }
                    updated |= redraw(view, image.pane);
                } else {
                    self.stale = true;
                }
            } else if matches!(fetched, Fetched::GivenUp)
                && no_longer_awaited(view, image.pane, image.image.id)
            {
                updated |= drop_stand_ins(view, image.pane);
            }
            // The next answer says what became of one that is gone.
        }
        Applied {
            updated,
            ask_again: false,
        }
    }
}

impl Asked {
    /// Whether the view still has of `pane` what it had when it asked.
    fn is_current(&self, view: &AttachViewState, pane: Uuid) -> bool {
        let since = self.panes.iter().position(|asked| *asked == pane);
        let since = since.and_then(|index| self.since.get(index).copied());
        view.attached_id == self.session
            && since == Some(view.image_sequences.get(&pane).copied().unwrap_or(0))
    }
}

/// Apply one pane's changes; whether they show now, and a frame is due for them.
fn place(
    view: &mut AttachViewState,
    pane: Uuid,
    sequence: u64,
    removed: &[u64],
    added: Vec<AttachPaneImage>,
) -> bool {
    if !has_pane(view, pane) {
        return false;
    }
    // Asked for from the start, the answer is all the pane shows.
    let whole = view.image_sequences.insert(pane, sequence).unwrap_or(0) == 0
        || removed.contains(&ALL_IMAGES);
    let images = view.pane_images.entry(pane).or_default();
    if whole {
        let changed = *images != added;
        *images = added;
        return changed && redraw(view, pane);
    }
    let before = images.len();
    // An older server that no longer knows what changed names again what the pane has already.
    images.retain(|image| {
        !removed.contains(&image.id) && !added.iter().any(|added| added.id == image.id)
    });
    let changed = images.len() != before || !added.is_empty();
    images.extend(added);
    changed && redraw(view, pane)
}

/// Forget that `pane` awaits the image `id`; whether it did.
fn no_longer_awaited(view: &mut AttachViewState, pane: Uuid, id: u64) -> bool {
    let Some(awaited) = view.awaited_images.get_mut(&pane) else {
        return false;
    };
    let before = awaited.len();
    awaited.retain(|image| image.id != id);
    let changed = awaited.len() != before;
    if awaited.is_empty() {
        view.awaited_images.remove(&pane);
    }
    changed
}

/// Have the next frame do without what stood in for images `pane` no longer awaits, if anything
/// did.
fn drop_stand_ins(view: &mut AttachViewState, pane: Uuid) -> bool {
    view.pane_image_payloads.stood_in(pane) && redraw(view, pane)
}

/// Put `images` in the order of their ids in `stack`.
pub(super) fn sort_as(images: &mut [AttachPaneImage], stack: &[u64]) {
    images.sort_by_key(|image| {
        let place = stack.iter().position(|id| *id == image.id);
        place.unwrap_or(usize::MAX)
    });
}

/// Whether `pane` is still open in the view's layout.
fn has_pane(view: &AttachViewState, pane: Uuid) -> bool {
    view.cached_layout_state.as_ref().is_none_or(|layout| {
        layout.panes.iter().any(|it| it.id == pane)
            || (layout.scene.surfaces.iter()).any(|surface| surface.pane_id == Some(pane))
    })
}

/// Have the next frame draw `pane`'s new images, which may come long after the text around them:
/// a frame without damage paints none. Nothing is due, and `false` returned, while the pane is
/// hidden or scrolled back; the frame that shows its live screen again draws them.
fn redraw(view: &mut AttachViewState, pane: Uuid) -> bool {
    let shows = !view.scrollback_active_for(pane)
        && view.cached_layout_state.as_ref().is_none_or(|layout| {
            (layout.scene.surfaces.iter())
                .any(|surface| surface.visible && surface.pane_id == Some(pane))
        });
    if shows {
        view.dirty
            .mark_pane_dirty(pane, AttachDirtySource::SceneChanged);
    }
    shows
}

pub(super) const fn placed(image: &PaneImage, raw_data: Arc<[u8]>) -> AttachPaneImage {
    AttachPaneImage {
        id: image.id,
        protocol: match image.protocol {
            ImageProtocol::Sixel => AttachImageProtocol::Sixel,
            ImageProtocol::KittyGraphics => AttachImageProtocol::KittyGraphics,
            ImageProtocol::Iterm2 => AttachImageProtocol::ITerm2,
        },
        raw_data,
        compression: CompressionId::None,
        position_row: image.position_row,
        position_col: image.position_col,
        cell_rows: image.cell_rows,
        cell_cols: image.cell_cols,
        pixel_width: image.pixel_width,
        pixel_height: image.pixel_height,
    }
}

/// Ask `client` for `asked`, with the images' bytes in the answer if `whole`.
pub(super) async fn request_answer<C: TypedDispatchClient>(
    mut client: C,
    asked: Asked,
    whole: bool,
) -> Result<Answer, String> {
    let Asked {
        session,
        panes,
        since,
    } = asked;
    if whole {
        let images = state::attach_pane_images(&mut client, session, panes, since)
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| format!("{error:?}"))?;
        return serde_json::from_slice(&images.encoded)
            .map(Answer::Whole)
            .map_err(|error| error.to_string());
    }
    match contents::image_deltas(&mut client, session, panes, since).await {
        Ok(Ok(deltas)) => Ok(Answer::Deltas(deltas)),
        Ok(Err(error)) => Err(format!("{error:?}")),
        Err(error) if error.is_service_absent() => Ok(Answer::NoContents),
        Err(error) => Err(error.to_string()),
    }
}

#[derive(Debug)]
struct SharedPace {
    pace: switchy_thread::sync::Mutex<Pace>,
    /// A part ended, so another may be asked for.
    ended: Notify,
}

/// A part under way.
struct Ticket<'a> {
    pace: &'a SharedPace,
    bytes: usize,
    asked_at: Instant,
    ended: bool,
}

impl SharedPace {
    fn new(remote: bool) -> Self {
        Self {
            pace: switchy_thread::sync::Mutex::new(if remote {
                Pace::remote()
            } else {
                Pace::local()
            }),
            ended: Notify::new(),
        }
    }

    fn pace(&self) -> switchy_thread::sync::MutexGuard<'_, Pace> {
        self.pace
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn ask(&self, rest: usize) -> Ticket<'_> {
        loop {
            // Before asking: a part that ends in between is not missed.
            let ended = self.ended.notified();
            let allowed = self.pace().ask(rest);
            if let Some(bytes) = allowed {
                return Ticket {
                    pace: self,
                    bytes,
                    asked_at: Instant::now(),
                    ended: false,
                };
            }
            ended.await;
        }
    }
}

impl Ticket<'_> {
    fn end(mut self, arrived: bool) {
        self.ended = true;
        let took = self.asked_at.elapsed();
        let mut pace = self.pace.pace();
        if arrived {
            pace.arrived(self.bytes, took);
        } else {
            pace.lost(self.bytes);
        }
        drop(pace);
        self.pace.ended.notify_waiters();
    }
}

impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        if !self.ended {
            self.pace.pace().abandoned(self.bytes);
            self.pace.ended.notify_waiters();
        }
    }
}

/// Fetch `missing` of this session and epoch, and send each as it is complete. Ends early when
/// nobody waits for them any more.
async fn fetch_contents<C>(
    client: C,
    pace: Arc<SharedPace>,
    (session, epoch): (Uuid, Uuid),
    missing: Vec<ImageContent>,
    sender: mpsc::UnboundedSender<(u64, Fetched)>,
) where
    C: TypedDispatchClient + Clone + Send + Sync + 'static,
{
    let mut tasks = switchy_async::task::JoinSet::new();
    for content in missing {
        let source = Source {
            client: client.clone(),
            pace: Arc::clone(&pace),
            session,
            epoch,
            content,
        };
        tasks.spawn(async move { (source.content.id, source.fetch().await) });
    }
    loop {
        let ended = switchy_async::select! {
            () = sender.closed() => return,
            ended = tasks.join_next() => ended,
        };
        match ended {
            Some(Ok(fetched)) => {
                if sender.send(fetched).is_err() {
                    return;
                }
            }
            Some(Err(error)) => switchy_log::warn!(%error, "fetching a pane image failed"),
            None => return,
        }
    }
}

/// One content, and where it comes from.
struct Source<C> {
    client: C,
    pace: Arc<SharedPace>,
    session: Uuid,
    epoch: Uuid,
    content: ImageContent,
}

enum Fault {
    Gone,
    Failed(String),
}

/// The bytes of a content as they are sent, while they arrive.
struct Assembly {
    bytes: Vec<u8>,
    /// Everything before it was asked for.
    next: usize,
}

impl<C: TypedDispatchClient + Clone + Send + Sync> Source<C> {
    async fn fetch(&self) -> Fetched {
        let id = self.content.id;
        if self.content.length > MAX_CONTENT {
            switchy_log::warn!(id, length = self.content.length, "pane image too large");
            return Fetched::GivenUp;
        }
        for failed in 0..ATTEMPTS {
            if failed > 0 {
                switchy_async::time::sleep(pause(failed)).await;
            }
            match self.fetch_once().await {
                Ok(bytes) => return Fetched::Content(bytes),
                Err(Fault::Gone) => return Fetched::Gone,
                Err(Fault::Failed(error)) => {
                    switchy_log::debug!(id, failed, %error, "fetching a pane image failed");
                }
            }
        }
        switchy_log::warn!(id, "pane image not fetched");
        Fetched::GivenUp
    }

    async fn fetch_once(&self) -> Result<Arc<[u8]>, Fault> {
        let length = usize::try_from(self.content.length)
            .map_err(|error| Fault::Failed(error.to_string()))?;
        // The first part tells how the content is sent.
        let ticket = self.pace.ask(length).await;
        let first = self.part(ticket, 0).await?;
        let sent = usize::try_from(first.sent_length).unwrap_or(usize::MAX);
        if sent > length || first.data.len() > sent {
            return Err(Fault::Failed(format!("{sent} bytes sent of {length}")));
        }
        let mut bytes = vec![0; sent];
        bytes[..first.data.len()].copy_from_slice(&first.data);
        let assembly = switchy_thread::sync::Mutex::new(Assembly {
            bytes,
            next: first.data.len(),
        });
        let (compression, sent_length) = (first.compression, first.sent_length);
        let mut workers: FuturesUnordered<_> = (0..MAX_CALLS)
            .map(|_| self.fetch_rest(&assembly, compression, sent_length))
            .collect();
        while let Some(ended) = workers.next().await {
            ended?;
        }
        drop(workers);
        let bytes = assembly
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .bytes;
        let checksum = self.content.checksum;
        // Reads all of it, more than once: not on a thread that serves the attachment.
        switchy_async::task::spawn_blocking(move || decoded(bytes, compression, length, checksum))
            .await
            .map_err(|error| Fault::Failed(error.to_string()))?
            .map_err(Fault::Failed)
    }

    /// Fetch parts nobody has asked for yet until there are none.
    async fn fetch_rest(
        &self,
        assembly: &switchy_thread::sync::Mutex<Assembly>,
        compression: ContentCompression,
        sent_length: u64,
    ) -> Result<(), Fault> {
        let assembly = || {
            assembly
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        loop {
            let rest = |assembly: &Assembly| assembly.bytes.len() - assembly.next;
            let left = rest(&assembly());
            if left == 0 {
                return Ok(());
            }
            let ticket = self.pace.ask(left).await;
            let (mut offset, end) = {
                let mut assembly = assembly();
                let start = assembly.next;
                assembly.next += ticket.bytes.min(rest(&assembly));
                (start, assembly.next)
            };
            let mut ticket = Some(ticket);
            // The server may send less than asked for; the remainder is this worker's.
            while offset < end {
                let ticket = match ticket.take() {
                    Some(ticket) => ticket,
                    None => self.pace.ask(end - offset).await,
                };
                let part = self.part(ticket, offset).await?;
                if part.compression != compression || part.sent_length != sent_length {
                    return Err(Fault::Failed(
                        "the content is now sent otherwise".to_owned(),
                    ));
                }
                let length = part.data.len().min(end - offset);
                if length == 0 {
                    return Err(Fault::Failed("an empty part".to_owned()));
                }
                assembly().bytes[offset..offset + length].copy_from_slice(&part.data[..length]);
                offset += length;
            }
        }
    }

    async fn part(&self, ticket: Ticket<'_>, offset: usize) -> Result<ContentPart, Fault> {
        let asked = u32::try_from(ticket.bytes).unwrap_or(u32::MAX);
        let mut client = self.client.clone();
        let (id, offset) = (self.content.id, offset as u64);
        let answer =
            contents::content_part(&mut client, self.session, self.epoch, id, offset, asked).await;
        ticket.end(answer.is_ok());
        match answer {
            Ok(Ok(part)) => Ok(part),
            Ok(Err(ContentError::Gone)) => Err(Fault::Gone),
            Ok(Err(error)) => Err(Fault::Failed(format!("{error:?}"))),
            Err(error) => Err(Fault::Failed(error.to_string())),
        }
    }
}

/// The content sent as `bytes`, if it is the one announced.
fn decoded(
    bytes: Vec<u8>,
    compression: ContentCompression,
    length: usize,
    checksum: u32,
) -> Result<Arc<[u8]>, String> {
    let id = match compression {
        ContentCompression::None => CompressionId::None,
        ContentCompression::Zstd => CompressionId::Zstd,
        ContentCompression::Lz4 => CompressionId::Lz4,
    };
    let raw = if id == CompressionId::None {
        bytes
    } else {
        bmux_ipc::compression::decompress_by_id_bounded(&bytes, id, length)
            .map_err(|error| error.to_string())?
    };
    let raw = bmux_image::ImageBytes::from(raw);
    if raw.len() != length || raw.checksum() != checksum {
        return Err("the bytes are not the ones announced".to_owned());
    }
    Ok(Arc::from(&*raw))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_ipc::InvokeServiceKind;
    use bmux_pane_runtime_plugin_api::attach_image_contents_v1::PaneImageDelta;
    use bmux_pane_runtime_plugin_api::attach_runtime_state::{AttachPaneImages, AttachStateError};
    use bmux_plugin_sdk::{
        TypedDispatchClientError, TypedDispatchClientResult, decode_service_message,
        encode_service_message,
    };
    use switchy_thread::sync::Mutex;

    const SESSION: Uuid = Uuid::from_u128(1);
    const PANE: Uuid = Uuid::from_u128(2);
    const EPOCH: Uuid = Uuid::from_u128(3);
    /// Less than the client asks for, so parts come back short.
    const PART: usize = 100_000;

    #[derive(Default)]
    struct Served {
        deltas: Vec<PaneImageDelta>,
        contents: BTreeMap<u64, (ContentCompression, Vec<u8>)>,
        without_contents: bool,
        /// Parts that fail, by the order in which they are asked for.
        failing: std::ops::Range<usize>,
        /// Parts that arrive changed.
        corrupted: std::ops::Range<usize>,
        parts: usize,
        /// Bytes of contents sent.
        sent: usize,
    }

    #[derive(Clone, Default)]
    struct Server(Arc<Mutex<Served>>);

    impl TypedDispatchClient for Server {
        async fn invoke_service_raw(
            &mut self,
            _capability: &str,
            _kind: InvokeServiceKind,
            interface: &str,
            operation: &str,
            payload: Vec<u8>,
        ) -> TypedDispatchClientResult<Vec<u8>> {
            switchy_async::task::yield_now().await;
            let failure = |message: &str| {
                Err(TypedDispatchClientError::transport(
                    interface, operation, message,
                ))
            };
            let mut served = self.0.lock().unwrap();
            if interface == "attach-image-contents-v1" && served.without_contents {
                return Err(TypedDispatchClientError::server_code(
                    interface,
                    operation,
                    bmux_ipc::ErrorCode::NotFound,
                    "no provider for service",
                ));
            }
            let reply = match operation {
                "image-deltas" => {
                    encode_service_message(&Ok::<_, AttachStateError>(PaneImageDeltas {
                        epoch: EPOCH,
                        deltas: served.deltas.clone(),
                    }))
                }
                "content-part" => {
                    let number = served.parts;
                    served.parts += 1;
                    if served.failing.contains(&number) {
                        return failure("lost");
                    }
                    let request: contents::ContentPartRequest =
                        decode_service_message(&payload).unwrap();
                    assert_eq!((request.session_id, request.epoch), (SESSION, EPOCH));
                    let part = served
                        .contents
                        .get(&request.id)
                        .map(|(compression, bytes)| {
                            let start = usize::try_from(request.offset).unwrap();
                            let length = PART
                                .min(usize::try_from(request.max_bytes).unwrap())
                                .min(bytes.len() - start);
                            let mut data = bytes[start..start + length].to_vec();
                            if served.corrupted.contains(&number) {
                                data[0] ^= 1;
                            }
                            ContentPart {
                                compression: *compression,
                                sent_length: bytes.len() as u64,
                                data,
                            }
                        });
                    served.sent += part.as_ref().map_or(0, |part| part.data.len());
                    encode_service_message(&part.ok_or(ContentError::Gone))
                }
                "attach-pane-images" => {
                    encode_service_message(&Ok::<_, AttachStateError>(AttachPaneImages {
                        encoded: serde_json::to_vec(&[AttachPaneImageDelta {
                            pane_id: PANE,
                            added: vec![placed(&image(7, 7, b"whole"), Arc::from(*b"whole"))],
                            removed: Vec::new(),
                            sequence: 1,
                        }])
                        .unwrap(),
                    }))
                }
                other => panic!("unexpected {other}"),
            };
            drop(served);
            Ok(reply.unwrap())
        }
    }

    fn image(id: u64, content: u64, raw: &[u8]) -> PaneImage {
        PaneImage {
            id,
            protocol: ImageProtocol::Sixel,
            content: ImageContent {
                id: content,
                length: raw.len() as u64,
                checksum: bmux_image::ImageBytes::from(raw.to_vec()).checksum(),
            },
            position_row: 0,
            position_col: 0,
            cell_rows: 1,
            cell_cols: 1,
            pixel_width: 8,
            pixel_height: 16,
        }
    }

    fn noise(seed: u8, length: usize) -> Vec<u8> {
        let mut state = u32::from(seed) + 1;
        std::iter::repeat_with(|| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            state.to_be_bytes()[0]
        })
        .take(length)
        .collect()
    }

    impl Server {
        fn show(&self, sequence: u64, removed: &[u64], images: &[(u64, u64, &[u8])]) {
            let mut served = self.0.lock().unwrap();
            for (_, content, raw) in images {
                served
                    .contents
                    .insert(*content, (ContentCompression::None, raw.to_vec()));
            }
            served.deltas = vec![PaneImageDelta {
                pane_id: PANE,
                added: images
                    .iter()
                    .map(|(id, content, raw)| image(*id, *content, raw))
                    .collect(),
                removed: removed.to_vec(),
                sequence,
            }];
        }

        fn parts(&self) -> usize {
            self.0.lock().unwrap().parts
        }

        fn sent(&self) -> usize {
            self.0.lock().unwrap().sent
        }
    }

    fn view() -> AttachViewState {
        AttachViewState::new(bmux_client::AttachOpenInfo {
            context_id: None,
            session_id: SESSION,
            can_write: true,
        })
    }

    fn shown(view: &AttachViewState) -> Vec<(u64, Vec<u8>)> {
        let images = view.pane_images.get(&PANE).into_iter().flatten();
        images.map(|it| (it.id, it.raw_data.to_vec())).collect()
    }

    /// Ask once and take in all that follows from it.
    async fn ask(fetch: &mut ImageFetch, view: &mut AttachViewState, server: &Server) -> Applied {
        let since = view.image_sequences.get(&PANE).copied().unwrap_or(0);
        let asked = Asked {
            session: view.attached_id,
            panes: vec![PANE],
            since: vec![since],
        };
        fetch.asked = Some(asked.clone());
        let answer = request_answer(server.clone(), asked, fetch.no_contents).await;
        let mut applied = fetch.apply(view, Some(server), Progress::Answered(answer));
        while !fetch.idle() {
            let progress = fetch.progress().await;
            let next = fetch.apply(view, Some(server), progress);
            applied.updated |= next.updated;
            applied.ask_again |= next.ask_again;
        }
        applied
    }

    const SHOWN: Applied = Applied {
        updated: true,
        ask_again: false,
    };

    fn shown_ids(view: &AttachViewState) -> Vec<u64> {
        shown(view).into_iter().map(|(id, _)| id).collect()
    }

    /// The view knows which images are awaited until they come, are given up, or an answer has
    /// others.
    #[switchy_async::test]
    async fn awaited_images_are_known_until_they_come_or_never_will() {
        let (server, mut view) = (Server::default(), view());
        let mut fetch = ImageFetch::new(false);
        let picture = noise(1, 5000);
        let content = Fetched::Content(Arc::from(picture.as_slice()));
        for (sequence, fetched) in [(1, content), (2, Fetched::GivenUp), (3, Fetched::Gone)] {
            let came = matches!(fetched, Fetched::Content(_));
            let kept = matches!(fetched, Fetched::Gone);
            view.held_images = super::super::held_images::HeldImages::default();
            server.show(sequence, &[sequence - 1], &[(sequence, 7, &picture)]);
            let asked = Asked {
                session: SESSION,
                panes: vec![PANE],
                since: vec![sequence - 1],
            };
            let answer = request_answer(server.clone(), asked.clone(), false).await;
            fetch.answered(&mut view, None::<&Server>, &asked, answer.unwrap());
            assert!(view.awaited_images.contains_key(&PANE), "{sequence}");
            let applied = fetch.apply(&mut view, None::<&Server>, Progress::Fetched(7, fetched));
            assert_eq!(applied.updated, came, "{sequence}: nothing stood in");
            assert_eq!(view.awaited_images.contains_key(&PANE), kept, "{sequence}");
        }
        // The next answer has nothing in its place.
        server.show(4, &[3], &[]);
        ask(&mut fetch, &mut view, &server).await;
        assert!(view.awaited_images.is_empty());
    }

    /// The server gives images lowest first, and what it removes and adds goes on top.
    #[switchy_async::test]
    async fn images_lie_as_the_server_stacks_them_whenever_they_arrive() {
        let (server, mut view) = (Server::default(), view());
        let mut fetch = ImageFetch::new(false);
        let (large, small, tiny) = (noise(1, 300_000), noise(2, 5000), noise(3, 50));
        server.show(1, &[], &[(9, 1, &large), (3, 2, &small), (5, 3, &tiny)]);
        ask(&mut fetch, &mut view, &server).await;
        assert_eq!(shown_ids(&view), [9, 3, 5], "the lowest arrived last");
        // The lowest is replaced by one still to be fetched, those over it are put there again.
        let other = noise(4, 400_000);
        let over: [(u64, u64, &[u8]); 2] = [(3, 2, &small), (5, 3, &tiny)];
        server.show(2, &[9, 3, 5], &[(10, 4, &other), over[0], over[1]]);
        let sent = server.sent();
        ask(&mut fetch, &mut view, &server).await;
        assert_eq!(shown_ids(&view), [10, 3, 5]);
        // In how many parts depends on which of those asked for at once comes back first.
        assert_eq!(server.sent() - sent, other.len(), "only it is fetched");
        // An older one that no longer knows what changed names all there are, in another order.
        server.show(3, &[], &[over[1], (10, 4, &other), over[0]]);
        ask(&mut fetch, &mut view, &server).await;
        assert_eq!(shown_ids(&view), [5, 10, 3]);
        // It says so, and what it does not name is gone.
        server.show(4, &[ALL_IMAGES], &[over[0], (10, 4, &other)]);
        ask(&mut fetch, &mut view, &server).await;
        assert_eq!(shown_ids(&view), [3, 10]);
        server.show(5, &[], &[over[1]]);
        ask(&mut fetch, &mut view, &server).await;
        assert_eq!(shown_ids(&view), [3, 10, 5]);
        // An older server gives them as they changed; its ids count up as they are placed.
        view.pane_images
            .get_mut(&PANE)
            .unwrap()
            .sort_by_key(|image| image.id);
        server.0.lock().unwrap().without_contents = true;
        ask(&mut fetch, &mut view, &server).await;
        ask(&mut fetch, &mut view, &server).await;
        assert_eq!(shown_ids(&view), [3, 5, 7, 10]);
    }

    #[switchy_async::test]
    async fn images_larger_than_a_reply_arrive_and_are_fetched_once() {
        for remote in [false, true] {
            let (server, mut view) = (Server::default(), view());
            let mut fetch = ImageFetch::new(remote);
            let (large, small) = (noise(1, 9 << 20), noise(2, 1000));
            server.show(1, &[], &[(1, 1, &large), (2, 2, &small)]);
            assert_eq!(ask(&mut fetch, &mut view, &server).await, SHOWN);
            // What takes least showed first.
            assert_eq!(shown(&view), [(1, large.clone()), (2, small.clone())]);
            assert!(view.dirty.needs_render(), "nothing would draw the images");

            // Moved, or shown again after the view forgot its images: nothing is fetched.
            let parts = server.parts();
            server.show(2, &[1], &[(1, 1, &large)]);
            assert_eq!(ask(&mut fetch, &mut view, &server).await, SHOWN);
            assert_eq!(shown(&view), [(2, small.clone()), (1, large.clone())]);
            view.image_sequences.clear();
            server.show(2, &[], &[(1, 1, &large)]);
            assert_eq!(ask(&mut fetch, &mut view, &server).await, SHOWN);
            assert_eq!(shown(&view), [(1, large)]);
            assert_eq!(server.parts(), parts);
        }
    }

    #[switchy_async::test]
    async fn compressed_contents_are_shown_as_announced() {
        let (server, mut view) = (Server::default(), view());
        let raw = b"the same line again\n".repeat(50_000);
        server.show(1, &[], &[(1, 1, &raw)]);
        let codec = bmux_ipc::compression::resolve_codec(CompressionId::Zstd).unwrap();
        let sent = codec
            .compress(&raw, bmux_ipc::compression::CompressionHint::BulkPayload)
            .unwrap();
        let sent = (ContentCompression::Zstd, sent);
        server.0.lock().unwrap().contents.insert(1, sent);
        let mut fetch = ImageFetch::new(true);
        assert_eq!(ask(&mut fetch, &mut view, &server).await, SHOWN);
        assert_eq!(shown(&view), [(1, raw)]);
    }

    #[switchy_async::test]
    async fn a_failed_or_damaged_part_is_fetched_again_and_given_up_in_the_end() {
        let large = noise(1, 500_000);
        let (server, mut view) = (Server::default(), view());
        server.show(1, &[], &[(1, 1, &large)]);
        server.0.lock().unwrap().failing = 0..1;
        server.0.lock().unwrap().corrupted = 1..2;
        let mut fetch = ImageFetch::new(false);
        assert_eq!(ask(&mut fetch, &mut view, &server).await, SHOWN);
        assert_eq!(shown(&view), [(1, large.clone())]);

        let (server, mut view) = (Server::default(), self::view());
        server.show(1, &[], &[(1, 1, &large)]);
        server.0.lock().unwrap().failing = 0..usize::MAX;
        let mut fetch = ImageFetch::new(false);
        let applied = ask(&mut fetch, &mut view, &server).await;
        assert_eq!(applied, Applied::default());
        assert_eq!(shown(&view), []);
        assert_eq!(server.parts(), 4);
        assert!(fetch.idle());
        // Nothing stays counted as under way, so the next image is fetched.
        server.0.lock().unwrap().failing = 0..0;
        server.show(2, &[], &[(2, 2, &large)]);
        ask(&mut fetch, &mut view, &server).await;
        assert_eq!(shown(&view), [(2, large)]);
    }

    #[switchy_async::test]
    async fn a_content_no_longer_shown_is_not_waited_for() {
        let (server, mut view) = (Server::default(), view());
        server.show(1, &[], &[(1, 1, b"one"), (2, 2, b"two")]);
        server.0.lock().unwrap().contents.remove(&2);
        let mut fetch = ImageFetch::new(false);
        let applied = ask(&mut fetch, &mut view, &server).await;
        assert!(applied.updated && applied.ask_again);
        assert_eq!(shown(&view), [(1, b"one".to_vec())]);
        assert_eq!(server.parts(), 2);
    }

    #[switchy_async::test]
    async fn answers_for_another_state_of_the_view_are_not_shown() {
        let (server, mut view) = (Server::default(), view());
        server.show(5, &[], &[(1, 1, b"one")]);
        let mut fetch = ImageFetch::new(false);
        let asked = Asked {
            session: SESSION,
            panes: vec![PANE],
            since: vec![4],
        };
        let request = || request_answer(server.clone(), asked.clone(), false);
        let answer = request().await.unwrap();
        let applied = fetch.answered(&mut view, Some(&server), &asked, answer);
        assert!(applied.ask_again && !applied.updated && fetch.idle());

        // The content comes after the view was cleared: kept, but not shown.
        view.image_sequences.insert(PANE, 4);
        let answer = request().await.unwrap();
        fetch.answered(&mut view, Some(&server), &asked, answer);
        view.image_sequences.clear();
        let mut ask_again = false;
        while !fetch.idle() {
            let progress = fetch.progress().await;
            let applied = fetch.apply(&mut view, Some(&server), progress);
            assert!(!applied.updated);
            ask_again |= applied.ask_again;
        }
        assert!(ask_again);
        assert_eq!(shown(&view), []);
        ask(&mut fetch, &mut view, &server).await;
        assert_eq!(shown(&view), [(1, b"one".to_vec())]);
        assert_eq!(server.parts(), 1);
    }

    #[switchy_async::test]
    async fn an_older_server_is_asked_for_everything_at_once() {
        let (server, mut view) = (Server::default(), view());
        server.0.lock().unwrap().without_contents = true;
        let mut fetch = ImageFetch::new(false);
        assert!(fetch.answers_at_once());
        assert!(ask(&mut fetch, &mut view, &server).await.ask_again);
        assert!(!fetch.answers_at_once());
        assert_eq!(ask(&mut fetch, &mut view, &server).await, SHOWN);
        assert_eq!(shown(&view), [(7, b"whole".to_vec())]);
    }

    /// A request that keeps failing is repeated with growing pauses, a few times.
    #[switchy_async::test]
    async fn a_failed_request_is_tried_again_a_few_times() {
        let mut view = view();
        let mut fetch = ImageFetch::new(false);
        let mut retries = 0;
        let started = Instant::now();
        loop {
            let failed = Progress::Answered(Err("lost".to_owned()));
            fetch.apply(&mut view, None::<&Server>, failed);
            if fetch.idle() {
                break;
            }
            let progress = fetch.progress().await;
            assert!(fetch.apply(&mut view, None::<&Server>, progress).ask_again);
            retries += 1;
        }
        assert_eq!(retries, ATTEMPTS - 1);
        assert!(started.elapsed() >= Duration::from_millis(250 + 500 + 1000));
    }

    const PIN: bmux_attach_pipeline::ScrollbackPin = bmux_attach_pipeline::ScrollbackPin {
        capture: None,
        pin_id: 1,
        total_scrolled_rows: 0,
        max_scrollback_offset: 0,
        stream_end: 0,
        created_epoch_secs: 0,
    };

    fn history(offset: usize) -> Request {
        Request {
            boundary: None,
            session: SESSION,
            pane: PANE,
            pin: Some(PIN),
            offset,
            width: 80,
            rows: 24,
            total: None,
            anchor: None,
            delta: 0,
        }
    }

    fn missing(contents: &[(u64, &[u8])]) -> MissingImages {
        let contents = contents
            .iter()
            .map(|(id, raw)| image(*id, *id, raw).content);
        MissingImages {
            epoch: EPOCH,
            contents: contents.collect(),
        }
    }

    /// The bytes a frozen window lacks arrive, and the window is due to be read again; scrolling
    /// on fetches nothing twice, and an image given up is not asked for again and again.
    #[switchy_async::test]
    async fn images_of_frozen_history_are_fetched_for_the_window_that_shows_them() {
        let (server, mut view) = (Server::default(), view());
        view.held_images.lock().enter(EPOCH);
        let mut fetch = ImageFetch::new(true);
        let large = noise(1, 3 << 20);
        server.show(1, &[], &[(1, 1, &large)]);
        fetch.show_history(
            &mut view,
            Some(&server),
            history(5),
            Some(missing(&[(1, &large)])),
        );
        assert!(
            fetch.idle(),
            "the panes' live images do not wait for history"
        );
        while server.parts() == 0 {
            switchy_async::task::yield_now().await;
        }
        // Scrolled on by a row while it is under way.
        fetch.show_history(
            &mut view,
            Some(&server),
            history(6),
            Some(missing(&[(1, &large)])),
        );
        assert_eq!(fetch.history_contents.len(), 1);
        let progress = fetch.progress().await;
        fetch.apply(&mut view, Some(&server), progress);
        assert_eq!(*view.held_images.lock().get(1).unwrap(), *large);
        assert!(view.history_images_due.remove(&PANE));
        assert_eq!(server.0.lock().unwrap().sent, large.len(), "nothing twice");

        // It arrived between the reading of a window and its display.
        fetch.show_history(
            &mut view,
            Some(&server),
            history(7),
            Some(missing(&[(1, &large)])),
        );
        assert!(view.history_images_due.remove(&PANE));
        assert!(fetch.history_contents.is_empty());

        // Gone from the server: said once, and the window left as it is.
        fetch.show_history(
            &mut view,
            Some(&server),
            history(8),
            Some(missing(&[(9, b"gone")])),
        );
        let progress = fetch.progress().await;
        fetch.apply(&mut view, Some(&server), progress);
        assert!(view.history_images_due.is_empty());
        fetch.show_history(
            &mut view,
            Some(&server),
            history(8),
            Some(missing(&[(9, b"gone")])),
        );
        assert!(fetch.history_contents.is_empty());
    }

    /// A window without missing images, or no scrollback at all, ends what was under way.
    #[switchy_async::test]
    async fn images_scrolled_past_are_not_fetched_on() {
        let (server, mut view) = (Server::default(), view());
        let mut fetch = ImageFetch::new(true);
        let large = noise(1, 3 << 20);
        server.show(1, &[], &[(1, 1, &large)]);
        fetch.show_history(
            &mut view,
            Some(&server),
            history(5),
            Some(missing(&[(1, &large)])),
        );
        fetch.show_history(&mut view, Some(&server), history(50), None);
        assert!(fetch.history_contents.is_empty());
        fetch.show_history(
            &mut view,
            Some(&server),
            history(5),
            Some(missing(&[(1, &large)])),
        );
        fetch.leave_history(&view);
        assert!(fetch.history_contents.is_empty() && fetch.history.is_empty());
    }
}
