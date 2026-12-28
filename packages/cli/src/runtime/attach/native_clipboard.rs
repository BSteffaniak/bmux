//! A native host's clipboard, without the attachment waiting for it.
//!
//! The operating system may take seconds to answer a clipboard request (the program that owns
//! the text is busy, or gone), and the host's callback returns only then. The attach loop must
//! go on forwarding keys and drawing frames meanwhile, so requests are answered on a thread of
//! their own, one after another in the order they were made. The loop learns the outcome as one
//! more event. A paste keeps its place in the input: what the user does after asking for it
//! waits in [`ClipboardWork`] until its text is there, or cannot be had.
use super::runtime::{NativeAttachEvent, NativeClipboardRequest};
use bmux_error::Result;
use std::collections::VecDeque;
use std::future::Future;
use std::task::Poll;
use std::time::Duration;
use switchy_async::sync::{mpsc, oneshot};
use switchy_thread::sync::{Arc, Mutex};
use switchy_uuid::Uuid;

/// The host's callback: returns once the operating system has done the work.
pub(super) type NativeClipboardCallback =
    Arc<Mutex<Box<dyn FnMut(NativeClipboardRequest) -> Result<Option<String>> + Send>>>;

/// Requests waiting for the operating system; more are refused.
const WAITING: usize = 32;

/// How long an ending attachment waits for copies still being made.
const LAST_COPIES: Duration = Duration::from_secs(1);

/// Input held behind a paste; past it the paste is given up, so nothing is lost silently.
const HELD_INPUT: usize = 4096;

type Answer = std::result::Result<Option<String>, String>;
/// Settles once a request is answered.
pub(super) type ClipboardAnswer = oneshot::Receiver<Answer>;

struct Request {
    request: NativeClipboardRequest,
    answer: oneshot::Sender<Answer>,
}

/// Where an attachment's clipboard requests go. Its clones share one queue.
#[derive(Clone)]
pub(super) struct NativeClipboard {
    requests: mpsc::BoundedSender<Request>,
}

/// The task serving the requests of a [`NativeClipboard`]; ends with its last clone.
pub(super) struct ClipboardService(switchy_async::task::JoinHandle<()>);

impl NativeClipboard {
    pub(super) fn start(callback: NativeClipboardCallback) -> (Self, ClipboardService) {
        let (requests, mut waiting) = mpsc::channel::<Request>(WAITING);
        let service = switchy_async::task::spawn(async move {
            while let Some(Request { request, answer }) = waiting.recv().await {
                let callback = Arc::clone(&callback);
                let result = switchy_async::task::spawn_blocking(move || {
                    callback
                        .lock()
                        .map_err(|_| "the clipboard callback failed before".to_owned())
                        .and_then(|mut callback| {
                            callback(request).map_err(|error| error.to_string())
                        })
                })
                .await;
                let _ = answer.send(
                    result.unwrap_or_else(|_| Err("the clipboard callback failed".to_owned())),
                );
            }
        });
        (Self { requests }, ClipboardService(service))
    }

    /// Ask for `request` to be done, after the ones before it.
    pub(super) fn ask(&self, request: NativeClipboardRequest) -> Result<ClipboardAnswer> {
        let (answer, answered) = oneshot::channel();
        self.requests
            .try_send(Request { request, answer })
            .map_err(|_| bmux_error::err!("the clipboard is busy"))?;
        Ok(answered)
    }
}

impl ClipboardService {
    /// The attachment ended: let the copies it still asked for be made, for a moment.
    pub(super) async fn finish(self) {
        let _ = switchy_async::time::timeout(LAST_COPIES, self.0).await;
    }
}

/// What a paste's text is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PasteKind {
    /// The clipboard, for whatever has the keyboard.
    Clipboard,
    /// The primary selection, for the pane that was clicked.
    Primary { pane: Uuid },
}

/// What had the keyboard when a paste was asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PasteTarget {
    pub attached: Uuid,
    pub pane: Option<Uuid>,
    pub prompt: Option<u64>,
    pub control: Option<bmux_plugin::surface::PluginSurfaceRegionId>,
}

struct PendingPaste {
    /// None until the text is asked for: a copy made before the paste is still being read.
    answer: Option<ClipboardAnswer>,
    kind: PasteKind,
    target: PasteTarget,
}

struct PendingCopy {
    answer: ClipboardAnswer,
    primary: bool,
}

/// Clipboard requests an attachment waits for, and the input a paste holds back.
#[derive(Default)]
pub(super) struct ClipboardWork {
    copies: VecDeque<PendingCopy>,
    paste: Option<PendingPaste>,
    held: VecDeque<NativeAttachEvent>,
    /// The host has said that it has no primary selection to offer.
    pub primary_refused: bool,
}

/// One finished request. Error texts are for the log: a backend's may quote the clipboard.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ClipboardDone {
    Copy {
        primary: bool,
        result: std::result::Result<(), String>,
    },
    Paste {
        kind: PasteKind,
        target: PasteTarget,
        text: Answer,
    },
}

impl ClipboardWork {
    pub(super) fn copying(&mut self, answer: ClipboardAnswer, primary: bool) {
        self.copies.push_back(PendingCopy { answer, primary });
    }

    /// Wait for a paste's text; without an `answer` it is still to be asked for.
    pub(super) fn pasting(
        &mut self,
        answer: Option<ClipboardAnswer>,
        kind: PasteKind,
        target: PasteTarget,
    ) {
        self.paste = Some(PendingPaste {
            answer,
            kind,
            target,
        });
    }

    /// The paste whose text is still to be asked for.
    pub(super) fn paste_to_ask(&self) -> Option<&PasteKind> {
        let paste = self.paste.as_ref()?;
        paste.answer.is_none().then_some(&paste.kind)
    }

    /// Its text was asked for, or cannot be: then the paste fails.
    pub(super) fn asked_paste(&mut self, answer: Option<ClipboardAnswer>) {
        if let Some(paste) = self.paste.as_mut() {
            paste.answer = Some(answer.unwrap_or_else(|| oneshot::channel().1));
        }
    }

    /// The next finished request; pending while none is waited for.
    pub(super) async fn done(&mut self) -> ClipboardDone {
        fn text(answer: std::result::Result<Answer, oneshot::error::RecvError>) -> Answer {
            answer.unwrap_or_else(|_| Err("the clipboard callback ended".to_owned()))
        }
        std::future::poll_fn(|context| {
            if let Some(copy) = self.copies.front_mut()
                && let Poll::Ready(answer) = std::pin::Pin::new(&mut copy.answer).poll(context)
            {
                let primary = copy.primary;
                self.copies.pop_front();
                return Poll::Ready(ClipboardDone::Copy {
                    primary,
                    result: text(answer).map(drop),
                });
            }
            if let Some(paste) = self.paste.as_mut()
                && let Some(answer) = paste.answer.as_mut()
                && let Poll::Ready(answer) = std::pin::Pin::new(answer).poll(context)
                && let Some(PendingPaste { kind, target, .. }) = self.paste.take()
            {
                return Poll::Ready(ClipboardDone::Paste {
                    kind,
                    target,
                    text: text(answer),
                });
            }
            Poll::Pending
        })
        .await
    }

    /// Hold `event` back if it must come after the paste being waited for; otherwise it is
    /// handed back to be handled now.
    pub(super) fn hold(&mut self, event: NativeAttachEvent) -> Option<NativeAttachEvent> {
        if self.paste.is_none() || !waits_for_paste(&event) {
            return Some(event);
        }
        // Only where the pointer ended up matters.
        if hovers(&event)
            && let Some(last) = self.held.back_mut()
            && hovers(last)
        {
            *last = event;
            return None;
        }
        self.held.push_back(event);
        None
    }

    /// Whether input waits behind a paste.
    pub(super) const fn holds_input(&self) -> bool {
        self.paste.is_some()
    }

    /// Whether so much input is held that the paste has to be given up.
    pub(super) fn overfull(&self) -> bool {
        self.held.len() > HELD_INPUT
    }

    /// Stop waiting for a paste; its text is dropped if it still comes.
    pub(super) fn give_up_paste(&mut self) -> bool {
        self.paste.take().is_some()
    }

    /// The input the paste held back, in order.
    pub(super) fn release(&mut self) -> VecDeque<NativeAttachEvent> {
        std::mem::take(&mut self.held)
    }
}

/// Whether `event` acts on what a paste acts on, or could change it.
const fn waits_for_paste(event: &NativeAttachEvent) -> bool {
    use bmux_frontend_runtime::input::InputEvent;
    match event {
        NativeAttachEvent::Input(input) => !matches!(input, InputEvent::Focus(_)),
        NativeAttachEvent::PointerAt { .. }
        | NativeAttachEvent::Mouse { .. }
        | NativeAttachEvent::Motion { .. }
        | NativeAttachEvent::Scroll { .. }
        | NativeAttachEvent::Accessibility { .. }
        | NativeAttachEvent::PasteFromClipboard => true,
        NativeAttachEvent::SetPaneZoom { .. }
        | NativeAttachEvent::SetPaneZoomTracked { .. }
        | NativeAttachEvent::Resize { .. }
        | NativeAttachEvent::Suspend { .. }
        | NativeAttachEvent::Visibility { .. }
        | NativeAttachEvent::Close
        | NativeAttachEvent::RetryPresentation { .. }
        | NativeAttachEvent::CopySelection => false,
    }
}

const fn hovers(event: &NativeAttachEvent) -> bool {
    use super::runtime::NativePanePointer;
    matches!(
        event,
        NativeAttachEvent::Motion { drag: None, .. }
            | NativeAttachEvent::PointerAt {
                event: NativePanePointer::Motion { drag: None, .. },
                ..
            }
    )
}
