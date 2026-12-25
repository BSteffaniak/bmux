//! Operating-system clipboard requests, run on a thread of their own.
//!
//! The attachment asks for the clipboard and waits for the answer. The operating system can
//! take seconds to give one: the program owning the selection may be busy, or gone. Neither
//! the window's thread, which would stop drawing, nor the attachment once its window closed
//! may depend on it, so a worker thread does the reading and writing.

use std::{
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

use bmux_cli::attach::NativeClipboardRequest;
use bmux_error::{Result, bail, err};
use bterm_native_platform::clipboard::{Clipboard, ClipboardError, MAX_CLIPBOARD_BYTES};

/// How often a waiter looks whether its window closed, while a request is outstanding.
const CLOSED_CHECK: Duration = Duration::from_millis(10);

type Answer = std::result::Result<Option<String>, String>;
/// What answers a request: the operating system's clipboard, or a test's.
type Backend = dyn FnMut(NativeClipboardRequest) -> Answer + Send;

/// Where a request is. A waiter that gives up takes a waiting request back, so it never
/// reaches the operating system; a started one runs to its end unobserved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Progress {
    Waiting,
    Started,
    Withdrawn,
}

struct Pending {
    request: NativeClipboardRequest,
    answer: mpsc::SyncSender<Answer>,
    progress: Arc<Mutex<Progress>>,
}

/// Asks the worker thread, which ends once every clone is dropped. A request made while the
/// worker is still busy with an abandoned one waits behind it, and more are refused.
#[derive(Clone)]
pub struct ClipboardWorker {
    requests: mpsc::SyncSender<Pending>,
}

impl ClipboardWorker {
    /// A worker for the operating system's clipboard.
    pub fn start() -> Self {
        let mut clipboard = Clipboard::new();
        Self::with_backend(Box::new(move |request| perform(&mut clipboard, request)))
    }

    fn with_backend(mut backend: Box<Backend>) -> Self {
        let (requests, pending) = mpsc::sync_channel::<Pending>(1);
        let worker = std::thread::Builder::new()
            .name("bterm-clipboard".into())
            .spawn(move || {
                while let Ok(pending) = pending.recv() {
                    if advance(&pending.progress, Progress::Started) {
                        let _ = pending.answer.send(backend(pending.request));
                    }
                }
            });
        if let Err(error) = worker {
            // Its receiver went with it: every request is refused.
            eprintln!("bterm: no clipboard: {error}");
        }
        Self { requests }
    }

    /// The clipboard's answer to `request`, waiting until `deadline` or until `closed`.
    ///
    /// # Errors
    /// The clipboard failed, the window closed, or the deadline passed. A write already
    /// handed to the operating system may still take effect after the last two.
    pub fn request(
        &self,
        request: NativeClipboardRequest,
        deadline: Instant,
        closed: impl Fn() -> bool,
    ) -> Result<Option<String>> {
        if let NativeClipboardRequest::WriteText(text) | NativeClipboardRequest::WritePrimary(text) =
            &request
            && text.len() > MAX_CLIPBOARD_BYTES
        {
            bail!("native clipboard payload exceeds transfer budget");
        }
        let (answer, answered) = mpsc::sync_channel(1);
        let progress = Arc::new(Mutex::new(Progress::Waiting));
        self.requests
            .try_send(Pending {
                request,
                answer,
                progress: Arc::clone(&progress),
            })
            .map_err(|_| err!("native clipboard request queue is unavailable"))?;
        loop {
            match answered.recv_timeout(CLOSED_CHECK) {
                Ok(answer) => return answer.map_err(bmux_error::Error::msg),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    bail!("native clipboard request rejected")
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            let reason = if closed() {
                "native window detached"
            } else if Instant::now() >= deadline {
                "native clipboard request timed out"
            } else {
                continue;
            };
            advance(&progress, Progress::Withdrawn);
            bail!("{reason}");
        }
    }
}

/// Move a waiting request to `next`; `false` when it already started or was withdrawn.
fn advance(progress: &Mutex<Progress>, next: Progress) -> bool {
    let mut progress = progress
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let waiting = *progress == Progress::Waiting;
    if waiting {
        *progress = next;
    }
    waiting
}

/// Clipboard text is never logged, and errors do not contain it.
fn perform(
    clipboard: &mut std::result::Result<Clipboard, ClipboardError>,
    request: NativeClipboardRequest,
) -> Answer {
    match clipboard {
        Ok(clipboard) => match request {
            NativeClipboardRequest::ReadText => clipboard.read_text().map(Some),
            NativeClipboardRequest::WriteText(text) => clipboard.write_text(text).map(|()| None),
            NativeClipboardRequest::ReadPrimary => clipboard.read_primary(),
            NativeClipboardRequest::WritePrimary(text) => {
                clipboard.write_primary(&text).map(|()| None)
            }
        },
        Err(error) => Err(*error),
    }
    .map_err(|error| format!("native clipboard: {error:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_test_support::wait::HANG_GUARD;

    fn guard() -> Instant {
        Instant::now() + HANG_GUARD
    }

    #[test]
    fn answers_come_from_another_thread() {
        let caller = std::thread::current().id();
        let worker = ClipboardWorker::with_backend(Box::new(move |request| {
            assert_ne!(std::thread::current().id(), caller);
            match request {
                NativeClipboardRequest::WriteText(_) => Ok(None),
                _ => Err("no text".into()),
            }
        }));
        let write = NativeClipboardRequest::WriteText("copied".into());
        assert_eq!(worker.request(write, guard(), || false).unwrap(), None);
        let error = worker
            .request(NativeClipboardRequest::ReadText, guard(), || false)
            .unwrap_err();
        assert_eq!(error.to_string(), "no text");
    }

    #[test]
    fn oversized_text_never_reaches_the_clipboard() {
        let worker = ClipboardWorker::with_backend(Box::new(|_| panic!("reached")));
        let text = "x".repeat(MAX_CLIPBOARD_BYTES + 1);
        for request in [
            NativeClipboardRequest::WriteText(text.clone()),
            NativeClipboardRequest::WritePrimary(text),
        ] {
            let error = worker.request(request, guard(), || false).unwrap_err();
            assert!(error.to_string().contains("transfer budget"));
        }
    }

    /// While the clipboard hangs, a closed window or a passed deadline still ends the wait,
    /// and a request withdrawn before its turn never runs.
    #[test]
    fn a_hung_clipboard_holds_nobody_and_withdrawn_requests_never_run() {
        let (started, starting) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let worker = ClipboardWorker::with_backend(Box::new(move |request| {
            let text = match request {
                NativeClipboardRequest::WriteText(text) => text,
                _ => "read".into(),
            };
            started.send(text).unwrap();
            let _ = released.recv();
            Ok(None)
        }));
        let write = |text: &str| NativeClipboardRequest::WriteText(text.into());
        let closed = std::sync::atomic::AtomicBool::new(false);
        let hung = std::thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                worker.request(write("hung"), guard(), || {
                    closed.load(std::sync::atomic::Ordering::Acquire)
                })
            });
            assert_eq!(starting.recv_timeout(HANG_GUARD).unwrap(), "hung");
            closed.store(true, std::sync::atomic::Ordering::Release);
            waiting.join().unwrap()
        });
        assert_eq!(hung.unwrap_err().to_string(), "native window detached");

        let late = worker.request(write("withdrawn"), Instant::now(), || false);
        assert!(late.unwrap_err().to_string().contains("timed out"));

        drop(release);
        let last = || worker.request(write("last"), guard(), || false);
        // Refused only until the worker has skipped the withdrawn request.
        let deadline = guard();
        while last().is_err() {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert_eq!(starting.recv_timeout(HANG_GUARD).unwrap(), "last");
    }
}
